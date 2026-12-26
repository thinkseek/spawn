//! `SemanticAxisClassifier`: front-end two-axis (`difficulty` × `urgency`) task classifier.
//!
//! Uses an unlimited fast LLM endpoint (`llm-two-axis`, default `SSD`) when configured
//! with a strict 6s fail-open timeout, and falls back deterministically to local
//! `rule-two-axis` (`classify_difficulty` + `classify_urgency`).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::{TaskDifficulty, TaskUrgency, classify_difficulty, classify_urgency};

use crate::config::env_value;

const DEFAULT_MODEL: &str = "model_api/seed-serving-dev-test-20261128";
const DEFAULT_SETTINGS_PATH: &str =
    "/data01/spawn-node/engine-homes/claude/seed-home/settings.json";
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
    let diff = TaskDifficulty::parse(v.get("difficulty")?.as_str()?)?;
    let urg = TaskUrgency::parse(v.get("urgency")?.as_str()?)?;
    Some((diff, urg))
}

fn call_llm_classifier(ep: &EndpointConfig, brief: &str) -> Option<(TaskDifficulty, TaskUrgency)> {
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
    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--fail",
            "--connect-timeout",
            "3",
            "--max-time",
            "6",
            "-X",
            "POST",
            "--config",
        ])
        .arg(&cfg_path)
        .args(["--data-binary", "@-"])
        .arg(format!("{}/v1/messages", ep.base_url))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(&body).ok()?;
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let resp: Value = serde_json::from_slice(&out.stdout).ok()?;
    let text: String = resp
        .get("content")?
        .as_array()?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    parse_axis_json(&text)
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
