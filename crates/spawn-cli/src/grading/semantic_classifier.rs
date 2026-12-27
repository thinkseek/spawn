//! `SemanticAxisClassifier`: front-end two-axis (`difficulty` × `urgency`) task classifier.
//!
//! Uses an unlimited fast LLM endpoint (`llm-two-axis`, default `SSD`) when configured
//! with bounded `429`/`5xx`/transient-error retries within an `8s` fail-open wall-clock cap
//! (`6s` per-attempt timeout), and falls back deterministically to local
//! `rule-two-axis` (`classify_difficulty` + `classify_urgency`).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::{TaskDifficulty, TaskUrgency, classify_difficulty, classify_urgency};

use crate::config::env_value;

const DEFAULT_MODEL: &str = "model_api/seed-serving-dev-test-20261128";
const DEFAULT_SETTINGS_PATH: &str =
    "/data01/spawn-node/engine-homes/claude/seed-home/settings.json";
const CONNECT_TIMEOUT_SECS: u64 = 3;
const ATTEMPT_TIMEOUT_SECS: u64 = 6;
const TOTAL_BUDGET: Duration = Duration::from_secs(8);
const MIN_RETRY_WINDOW: Duration = Duration::from_secs(2);
const RETRY_BACKOFF_MS: [u64; 2] = [1_100, 2_200];
const SYSTEM_PROMPT: &str = "Classify this developer chat task into strict JSON ONLY (no markdown, no extra text): \
{\"difficulty\":\"l1|l2|l3\",\"urgency\":\"interactive|async\"}. \
L1=mechanical typo/config/doc/lint/boilerplate (even multi-file); \
L2=standard feature/parser/engine/Cairn spec/tests/bugfix; \
L3=concurrency/lock-free/Raft Fig.8/security/sandbox escape/compiler soundness/wire-compat/architecture redesign. \
Urgency defaults to interactive unless prompt explicitly defers (overnight/nightly/background/batch/async/今晚/明早/后台/不急/异步/定期/离线/批跑).";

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

fn load_endpoint(force_llm: bool) -> Option<EndpointConfig> {
    let model = env_value("SPAWN_AXIS_CLASSIFIER_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into());
    if let (Some(base), Some(tok)) = (
        env_value("SPAWN_AXIS_CLASSIFIER_BASE_URL"),
        env_value("SPAWN_AXIS_CLASSIFIER_TOKEN"),
    ) {
        return Some(EndpointConfig {
            base_url: base.trim_end_matches('/').into(),
            model,
            token: zeroize::Zeroizing::new(tok),
        });
    }
    let settings_path = env_value("SPAWN_AXIS_CLASSIFIER_SETTINGS")
        .or_else(|| force_llm.then(|| DEFAULT_SETTINGS_PATH.into()))?;
    let raw = fs::read_to_string(settings_path).ok()?;
    let env = serde_json::from_str::<Value>(&raw)
        .ok()?
        .get("env")?
        .clone();
    let base = env
        .get("ANTHROPIC_BASE_URL")?
        .as_str()?
        .trim_end_matches('/');
    let tok = env
        .get("ANTHROPIC_AUTH_TOKEN")
        .or_else(|| env.get("ANTHROPIC_API_KEY"))?
        .as_str()?;
    Some(EndpointConfig {
        base_url: base.into(),
        model,
        token: zeroize::Zeroizing::new(tok.into()),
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
        let Ok(text) = std::str::from_utf8(stdout) else {
            return AttemptOutcome::NonRetryable;
        };
        let Some((body, code_str)) = text.rsplit_once('\n') else {
            return AttemptOutcome::NonRetryable;
        };
        let Ok(status) = code_str.trim().parse::<u16>() else {
            return AttemptOutcome::NonRetryable;
        };
        return match status {
            200 => parse_messages_response(body.as_bytes())
                .map_or(AttemptOutcome::NonRetryable, |(d, u)| {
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
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let cfg_path =
        std::env::temp_dir().join(format!("spawn-axis-{}-{nanos}.cfg", std::process::id()));
    let escaped = ep.token.replace('\\', "\\\\").replace('"', "\\\"");
    let mut cfg = zeroize::Zeroizing::new(String::from(
        "header = \"Content-Type: application/json\"\nheader = \"anthropic-version: 2023-06-01\"\n",
    ));
    let _ = writeln!(cfg, "header = \"x-api-key: {escaped}\"");
    let _ = writeln!(cfg, "header = \"Authorization: Bearer {escaped}\"");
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
/// (`rules` = instant local fallback; `llm` = prefer unlimited `SSD` with 6s fail-open;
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
