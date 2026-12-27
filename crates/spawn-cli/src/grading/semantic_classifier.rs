//! `SemanticAxisClassifier`: front-end two-axis (`difficulty` × `urgency`) task classifier.
//!
//! Uses an unlimited fast LLM endpoint (`llm-two-axis`, default `SSD`) when configured
//! with bounded `429`/`5xx`/transient-error retries within an `8s` fail-open wall-clock cap
//! (`6s` per-attempt timeout), and falls back deterministically to local
//! `rule-two-axis` (`classify_difficulty` + `classify_urgency`).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::{TaskDifficulty, TaskUrgency, classify_difficulty, classify_urgency};

use crate::config::{env_value, read_token_file};

const DEFAULT_MODEL: &str = "model_api/seed-serving-dev-test-20261128";
const DEFAULT_SETTINGS_PATH: &str =
    "/data01/spawn-node/engine-homes/claude/seed-home/settings.json";
const CONNECT_TIMEOUT_SECS: u64 = 3;
const ATTEMPT_TIMEOUT_SECS: u64 = 6;
const TOTAL_BUDGET: Duration = Duration::from_secs(8);
const MIN_RETRY_WINDOW: Duration = Duration::from_secs(2);
const RETRY_BACKOFF_MS: [u64; 2] = [1_100, 2_200];
const SYSTEM_PROMPT: &str = "Classify the software engineering task along two ORTHOGONAL axes into strict JSON ONLY \
(no markdown, no extra text): {\"difficulty\":\"l1|l2|l3\",\"urgency\":\"interactive|async\"}.\n\
Axis 1 — difficulty (technical depth & systemic risk ONLY; NEVER inflate difficulty just because \
a task is urgent/alerting, long, or multi-file):\n\
- l1 (Mechanical): Deterministic edit, simple lookup, or format/lint audit with zero design, \
algorithmic, or analytical decisions (typo, copy, config/whitelist/flag/version edit, read-only \
list/grep query, unused/dead-code/link cleanup, or repetitive boilerplate following an existing \
template — still l1 even across many files).\n\
- l2 (Self-Contained Engineering): Well-specified feature, UI, API, evaluation/benchmark/replay \
analysis report, test suite, localized bugfix (including routine mutex/file locking or a broken \
cron/cleanup job), OR building a standalone/greenfield module, algorithm, codec, engine, or domain \
spec checked by existing tests/verifiers (clear spec, no live systemic blast radius, and not \
modifying a production compiler/verifier backend itself).\n\
- l3 (Systems Core / Security / Formal Theory): High-blast-radius systems core or deep open-ended \
reasoning — subtle production concurrency/distributed-consensus/lock-free/weak-memory/deadlock/\
race root-cause; storage or VCS object-db data-loss root-cause; security/sandbox/auth red-team \
audits; adversarial worst-case complexity engines (e.g. anti-ReDoS); modifying a production \
compiler/SMT-solver backend itself (soundness, incremental solver internals); zero-downtime \
wire-protocol or crash-safe upgrade state machines; cross-cutting architecture redesign; or \
system-wide formal proof/fault-injection/theoretical algorithm research (still l3 even if one sentence).\n\
Axis 2 — urgency (whether a human or live incident is actively waiting RIGHT NOW):\n\
- interactive (default): Caller is waiting in the foreground, wants to test/merge/demo immediately, \
or is handling a live alert/outage/blocking error (urgent/live-incident phrasing overrides any \
mention of historical batch jobs).\n\
- async: Caller accepts deferred/background delivery with no live waiting — explicit async/\
background/nightly/batch/offline/periodic patrol/idle compute, OR any relaxed deadline (tonight, \
tomorrow, before end of day/within today, this week, next cycle, no rush, save report to scratch).";

#[cfg(test)]
pub(super) const PROMPT_TEXT: &str = SYSTEM_PROMPT;

/// Provenance of a two-axis classification (`llm-two-axis` vs local `rule-two-axis`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub(crate) enum ClassifierSource {
    /// Classified via fast unlimited LLM (`SSD`) with fail-open timeout.
    LlmTwoAxis { model: String },
    /// Classified locally via deterministic bilingual keyword rules.
    RuleTwoAxis {},
}

/// Combined front-end two-axis classification fed into `EffectFirstRouter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AxisClassification {
    pub difficulty: TaskDifficulty,
    pub urgency: TaskUrgency,
    pub source: ClassifierSource,
}

struct EndpointConfig {
    base_url: String,
    model: String,
    token: zeroize::Zeroizing<String>,
}

fn sanitize_token(raw: String) -> Option<zeroize::Zeroizing<String>> {
    let raw = zeroize::Zeroizing::new(raw);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return None;
    }
    Some(zeroize::Zeroizing::new(trimmed.to_string()))
}

pub(super) fn resolve_endpoint_token(
    env_token: Option<String>,
    token_file: Option<&str>,
) -> Option<zeroize::Zeroizing<String>> {
    if let Some(raw) = env_token {
        return sanitize_token(raw);
    }
    let path = Path::new(token_file?.trim());
    if !path.is_absolute() {
        return None;
    }
    read_token_file("SPAWN_AXIS_CLASSIFIER_TOKEN_FILE", path).ok()
}

fn load_endpoint(force_llm: bool) -> Option<EndpointConfig> {
    let model = env_value("SPAWN_AXIS_CLASSIFIER_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into());
    if let Some(base) = env_value("SPAWN_AXIS_CLASSIFIER_BASE_URL") {
        let tok = resolve_endpoint_token(
            env_value("SPAWN_AXIS_CLASSIFIER_TOKEN"),
            env_value("SPAWN_AXIS_CLASSIFIER_TOKEN_FILE").as_deref(),
        )?;
        return Some(EndpointConfig {
            base_url: base.trim_end_matches('/').into(),
            model,
            token: tok,
        });
    }
    let settings_path = env_value("SPAWN_AXIS_CLASSIFIER_SETTINGS")
        .or_else(|| force_llm.then(|| DEFAULT_SETTINGS_PATH.into()))?;
    let raw = zeroize::Zeroizing::new(fs::read_to_string(settings_path).ok()?);
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    let env = parsed.get("env")?;
    let base = env
        .get("ANTHROPIC_BASE_URL")?
        .as_str()?
        .trim_end_matches('/');
    let tok = env
        .get("ANTHROPIC_AUTH_TOKEN")
        .or_else(|| env.get("ANTHROPIC_API_KEY"))?
        .as_str()?;
    let tok = sanitize_token(tok.into())?;
    Some(EndpointConfig {
        base_url: base.into(),
        model,
        token: tok,
    })
}

/// Extract `(TaskDifficulty, TaskUrgency)` from raw LLM text output.
pub(crate) fn parse_axis_json(raw: &str) -> Option<(TaskDifficulty, TaskUrgency)> {
    let end = raw.rfind('}')?;
    let start = raw[..=end].rfind('{')?;
    let v: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let diff = TaskDifficulty::parse(&v.get("difficulty")?.as_str()?.trim().to_ascii_lowercase())?;
    let urg = TaskUrgency::parse(&v.get("urgency")?.as_str()?.trim().to_ascii_lowercase())?;
    Some((diff, urg))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttemptOutcome {
    Parsed(TaskDifficulty, TaskUrgency),
    Retryable,
    NonRetryable,
}

fn parse_messages_response(body: &[u8]) -> Option<(TaskDifficulty, TaskUrgency)> {
    let resp: Value = serde_json::from_slice(body).ok()?;
    let text: String = resp
        .get("content")?
        .as_array()?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    parse_axis_json(&text)
}

pub(super) fn classify_curl_output(exit_code: Option<i32>, stdout: &[u8]) -> AttemptOutcome {
    if exit_code == Some(0) {
        let Some(pos) = stdout.iter().rposition(|&b| b == b'\n') else {
            return AttemptOutcome::NonRetryable;
        };
        let (body, code_bytes) = (&stdout[..pos], &stdout[pos + 1..]);
        let Ok(code_str) = std::str::from_utf8(code_bytes) else {
            return AttemptOutcome::NonRetryable;
        };
        let Ok(status) = code_str.trim().parse::<u16>() else {
            return AttemptOutcome::NonRetryable;
        };
        return match status {
            200 => parse_messages_response(body).map_or(AttemptOutcome::NonRetryable, |(d, u)| {
                AttemptOutcome::Parsed(d, u)
            }),
            408 | 429 | 500..=599 => AttemptOutcome::Retryable,
            _ => AttemptOutcome::NonRetryable,
        };
    }
    match exit_code {
        Some(28 | 35 | 52 | 55 | 56) => AttemptOutcome::Retryable,
        _ => AttemptOutcome::NonRetryable,
    }
}

pub(super) fn run_with_retry<F>(
    max_budget: Duration,
    backoffs: &[Duration],
    mut attempt_fn: F,
) -> Option<(TaskDifficulty, TaskUrgency)>
where
    F: FnMut(u64) -> AttemptOutcome,
{
    let start = Instant::now();
    for attempt in 0..=backoffs.len() {
        let rem_secs = max_budget.saturating_sub(start.elapsed()).as_secs();
        if rem_secs == 0 {
            break;
        }
        let timeout_secs = rem_secs.min(ATTEMPT_TIMEOUT_SECS);
        match attempt_fn(timeout_secs) {
            AttemptOutcome::Parsed(d, u) => return Some((d, u)),
            AttemptOutcome::NonRetryable => return None,
            AttemptOutcome::Retryable => {
                let Some(&delay) = backoffs.get(attempt) else {
                    break;
                };
                if start.elapsed() + delay + MIN_RETRY_WINDOW > max_budget {
                    break;
                }
                std::thread::sleep(delay);
            }
        }
    }
    None
}

fn call_llm_classifier(ep: &EndpointConfig, brief: &str) -> Option<(TaskDifficulty, TaskUrgency)> {
    call_llm_classifier_with_policy(
        ep,
        brief,
        TOTAL_BUDGET,
        &RETRY_BACKOFF_MS.map(Duration::from_millis),
    )
}

fn call_llm_classifier_with_policy(
    ep: &EndpointConfig,
    brief: &str,
    max_budget: Duration,
    backoffs: &[Duration],
) -> Option<(TaskDifficulty, TaskUrgency)> {
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    if ep.token.is_empty() || ep.token.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return None;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let cfg_path =
        std::env::temp_dir().join(format!("spawn-axis-{}-{nanos}.cfg", std::process::id()));
    let escaped = zeroize::Zeroizing::new(ep.token.replace('\\', "\\\\").replace('"', "\\\""));
    let mut cfg = zeroize::Zeroizing::new(String::from(
        "header = \"Content-Type: application/json\"\nheader = \"anthropic-version: 2023-06-01\"\n",
    ));
    let _ = writeln!(cfg, "header = \"x-api-key: {}\"", escaped.as_str());
    let _ = writeln!(
        cfg,
        "header = \"Authorization: Bearer {}\"",
        escaped.as_str()
    );
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&cfg_path).ok()?;
    let _guard = TempGuard(cfg_path.clone());
    file.write_all(cfg.as_bytes()).ok()?;
    drop(file);

    let body = serde_json::to_vec(&json!({
        "model": ep.model,
        "max_tokens": 2048,
        "system": SYSTEM_PROMPT,
        "messages": [{"role": "user", "content": brief}],
    }))
    .ok()?;
    let url = format!("{}/v1/messages", ep.base_url);
    run_with_retry(max_budget, backoffs, |timeout_secs| {
        let connect_secs = timeout_secs.min(CONNECT_TIMEOUT_SECS).to_string();
        let max_secs = timeout_secs.to_string();
        let Ok(mut child) = Command::new("curl")
            .args([
                "--silent",
                "--connect-timeout",
                &connect_secs,
                "--max-time",
                &max_secs,
                "-w",
                "\n%{http_code}",
                "-X",
                "POST",
                "--config",
            ])
            .arg(&cfg_path)
            .args(["--data-binary", "@-"])
            .arg(&url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return AttemptOutcome::NonRetryable;
        };
        let Some(mut stdin) = child.stdin.take() else {
            return AttemptOutcome::NonRetryable;
        };
        if stdin.write_all(&body).is_err() {
            return AttemptOutcome::NonRetryable;
        }
        drop(stdin);
        match child.wait_with_output() {
            Ok(out) => classify_curl_output(out.status.code(), &out.stdout),
            Err(_) => AttemptOutcome::NonRetryable,
        }
    })
}

#[cfg(test)]
pub(super) fn classify_endpoint_for_test(
    base_url: &str,
    model: &str,
    token: &str,
    brief: &str,
    max_budget: Duration,
    backoffs: &[Duration],
) -> Option<(TaskDifficulty, TaskUrgency)> {
    let ep = EndpointConfig {
        base_url: base_url.trim_end_matches('/').into(),
        model: model.into(),
        token: zeroize::Zeroizing::new(token.into()),
    };
    call_llm_classifier_with_policy(&ep, brief, max_budget, backoffs)
}

/// Classify a task brief for live dispatch, honoring `SPAWN_AXIS_CLASSIFIER_MODE`
/// (`rules` = instant local fallback; `llm` = prefer unlimited `SSD` with `8s` total fail-open budget / `6s` per attempt;
/// unset = use `llm-two-axis` when configured, else deterministic `rule-two-axis`).
pub(crate) fn classify_for_dispatch(brief: &str) -> AxisClassification {
    match env_value("SPAWN_AXIS_CLASSIFIER_MODE")
        .as_deref()
        .map(str::trim)
    {
        Some("rules") => AxisClassification {
            difficulty: classify_difficulty(brief).difficulty,
            urgency: classify_urgency(brief),
            source: ClassifierSource::RuleTwoAxis {},
        },
        Some("llm") => classify_task_axes(brief, true),
        _ => classify_task_axes(brief, false),
    }
}

/// Classify a task brief into `(difficulty, urgency)` via `llm-two-axis` with deterministic
/// fail-open fallback to `rule-two-axis`.
pub(crate) fn classify_task_axes(brief: &str, force_llm: bool) -> AxisClassification {
    if let Some(ep) = load_endpoint(force_llm)
        && let Some((difficulty, urgency)) = call_llm_classifier(&ep, brief)
    {
        return AxisClassification {
            difficulty,
            urgency,
            source: ClassifierSource::LlmTwoAxis { model: ep.model },
        };
    }
    AxisClassification {
        difficulty: classify_difficulty(brief).difficulty,
        urgency: classify_urgency(brief),
        source: ClassifierSource::RuleTwoAxis {},
    }
}
