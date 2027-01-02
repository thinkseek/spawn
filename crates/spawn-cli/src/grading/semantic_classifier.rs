//! `SemanticAxisClassifier`: two-axis (`difficulty` × `urgency`) task classifier with ordered
//! LLM fallback, 1h persistent cooldown on hard/repeated errors, and `rule-two-axis` fallback.

use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::{
    TaskDifficulty, TaskUrgency, classify_axes_fast_path, classify_difficulty, classify_urgency,
};

use crate::config::{env_value, read_token_file};

const ARK_MODEL: &str = "deepseek-v4.1-flash-1214";
const ARK_SETTINGS_PATH: &str = "/data01/spawn-node/engine-homes/claude/ark-plan/settings.json";
const SEED_MODEL: &str = "model_api/seed-serving-dev-test-20261128";
const SEED_SETTINGS_PATH: &str = "/data01/spawn-node/engine-homes/claude/seed-home/settings.json";
const CONNECT_TIMEOUT_SECS: u64 = 3;
const ATTEMPT_TIMEOUT_SECS: u64 = 12;
const TOTAL_BUDGET: Duration = Duration::from_secs(16);
const CHAIN_TOTAL_BUDGET: Duration = Duration::from_secs(24);
const MIN_RETRY_WINDOW: Duration = Duration::from_secs(2);
const RETRY_BACKOFF_MS: [u64; 2] = [1_100, 2_200];
const MAX_FALLBACK_ENDPOINTS: usize = 8;
const DEFAULT_COOLDOWN_SECS: u64 = 3_600;
const PROBE_LEASE_SECS: u64 = 30;
const SOFT_TRIP_STREAK: u8 = 2;
const MAX_STATE_BYTES: u64 = 65_536;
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

/// Provenance of a two-axis classification (`llm-two-axis`, `compiled-fast-path`, or `rule-two-axis`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub(crate) enum ClassifierSource {
    /// Classified via fast unlimited LLM (`SSD`) with fail-open timeout.
    LlmTwoAxis { model: String },
    /// High-confidence Layer-0 compiled fast path (`brief-v5`, `<0.02ms`, 0 LLM tokens).
    CompiledFastPath {},
    /// Classified locally via deterministic bilingual keyword rules (fallback or `rules` mode).
    RuleTwoAxis {},
}

/// Combined front-end two-axis classification fed into `EffectFirstRouter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AxisClassification {
    pub difficulty: TaskDifficulty,
    pub urgency: TaskUrgency,
    pub source: ClassifierSource,
}

pub(super) struct EndpointConfig {
    pub base_url: String,
    pub model: String,
    pub token: zeroize::Zeroizing<String>,
}

fn sanitize_token(raw: String) -> Option<zeroize::Zeroizing<String>> {
    let raw = zeroize::Zeroizing::new(raw);
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')))
        .then(|| zeroize::Zeroizing::new(trimmed.to_string()))
}

pub(super) fn resolve_endpoint_token(
    env_tok: Option<String>,
    tok_file: Option<&str>,
) -> Option<zeroize::Zeroizing<String>> {
    if let Some(raw) = env_tok {
        return sanitize_token(raw);
    }
    let path = Path::new(tok_file?.trim());
    path.is_absolute()
        .then(|| read_token_file("SPAWN_AXIS_CLASSIFIER_TOKEN_FILE", path).ok())
        .flatten()
}

fn load_settings_ep(path: &str, model: &str) -> Option<EndpointConfig> {
    let raw = zeroize::Zeroizing::new(fs::read_to_string(path).ok()?);
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let env = parsed.get("env")?;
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
        model: model.into(),
        token: sanitize_token(tok.into())?,
    })
}

fn now_dur() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn create_private(path: &Path, bytes: &[u8]) -> bool {
    let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    else {
        return false;
    };
    f.write_all(bytes).is_ok() || {
        let _ = fs::remove_file(path);
        false
    }
}

fn is_valid_scheme(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

pub(super) fn endpoint_key(url: &str, model: &str) -> String {
    let u = url.split(['?', '#']).next().unwrap_or(url);
    let u = u.trim_end_matches('/');
    let (s, rest) = match u.split_once("://") {
        Some((cand, r)) if !cand.contains('/') && is_valid_scheme(cand) => (cand, r),
        _ => ("", u.strip_prefix("//").unwrap_or(u)),
    };
    let (auth, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let (p1, p2) = if s.is_empty() { ("", "") } else { (s, "://") };
    format!(
        "{p1}{p2}{host}{}{path}|{model}",
        if path.is_empty() { "" } else { "/" }
    )
}

fn load_endpoints(force_llm: bool) -> Vec<EndpointConfig> {
    load_endpoints_from(force_llm, env_value, ARK_SETTINGS_PATH, SEED_SETTINGS_PATH)
}

fn load_endpoints_from<F>(
    force_llm: bool,
    env: F,
    ark_settings: &str,
    seed_settings: &str,
) -> Vec<EndpointConfig>
where
    F: Fn(&str) -> Option<String>,
{
    let model = env("SPAWN_AXIS_CLASSIFIER_MODEL").unwrap_or_else(|| ARK_MODEL.into());
    let has_primary = env("SPAWN_AXIS_CLASSIFIER_BASE_URL").is_some();
    let mut cands: Vec<EndpointConfig> = std::iter::once(String::new())
        .chain((1..=MAX_FALLBACK_ENDPOINTS).map(|i| format!("FALLBACK_{i}_")))
        .filter_map(|pfx| {
            let k = |s: &str| format!("SPAWN_AXIS_CLASSIFIER_{pfx}{s}");
            let base = env(&k("BASE_URL"))?;
            let token = resolve_endpoint_token(env(&k("TOKEN")), env(&k("TOKEN_FILE")).as_deref())?;
            Some(EndpointConfig {
                base_url: base.trim_end_matches('/').into(),
                model: env(&k("MODEL")).unwrap_or_else(|| model.clone()),
                token,
            })
        })
        .collect();
    if let Some(path) = env("SPAWN_AXIS_CLASSIFIER_SETTINGS") {
        cands.extend(load_settings_ep(&path, &model));
    } else if cands.is_empty() && !has_primary && force_llm {
        cands.extend(load_settings_ep(ark_settings, &model));
        if Path::new(seed_settings).is_file() {
            cands.extend(load_settings_ep(seed_settings, SEED_MODEL));
        }
    }
    let mut out: Vec<EndpointConfig> = Vec::new();
    for ep in cands {
        let key = endpoint_key(&ep.base_url, &ep.model);
        if !out
            .iter()
            .any(|e| endpoint_key(&e.base_url, &e.model) == key)
        {
            out.push(ep);
        }
    }
    out
}

#[derive(Default)]
pub(super) struct CooldownTracker {
    path: Option<PathBuf>,
    cooldown_secs: u64,
    stamp: Option<(Option<SystemTime>, u64)>,
    degraded: HashMap<String, u64>,
    streaks: HashMap<String, u8>,
}

impl CooldownTracker {
    pub(super) fn new(path: Option<PathBuf>, cooldown_secs: u64) -> Self {
        Self {
            path,
            cooldown_secs,
            ..Self::default()
        }
    }
    fn reload(&mut self) {
        let Some(p) = self.path.as_deref() else {
            return;
        };
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
            .bits()
            .cast_signed();
        let f = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(p)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.stamp.take().is_some() {
                    self.degraded.clear();
                }
                return;
            }
            Err(_) => return,
        };
        let Ok(meta) = f.metadata() else { return };
        let stamp = Some((meta.modified().ok(), meta.ino()));
        if !meta.file_type().is_file() || meta.len() > MAX_STATE_BYTES || stamp == self.stamp {
            return;
        }
        let mut buf = Vec::new();
        if f.take(MAX_STATE_BYTES + 1).read_to_end(&mut buf).is_ok()
            && buf.len() as u64 <= MAX_STATE_BYTES
            && let Ok(parsed) = serde_json::from_slice(&buf)
        {
            self.degraded = parsed;
            self.stamp = stamp;
        }
    }
    fn save(&mut self, now: u64) {
        self.degraded.retain(|_, until| now < *until);
        let (Some(p), Ok(buf)) = (self.path.as_deref(), serde_json::to_vec(&self.degraded)) else {
            return;
        };
        let Some(dir) = p.parent() else { return };
        let tmp = dir.join(format!(
            ".axis-cd-{}-{}.tmp",
            std::process::id(),
            now_dur().as_nanos()
        ));
        if fs::create_dir_all(dir).is_err() || !create_private(&tmp, &buf) {
            return;
        }
        if fs::rename(&tmp, p).is_ok() {
            self.stamp = fs::symlink_metadata(p)
                .ok()
                .map(|m| (m.modified().ok(), m.ino()));
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
    pub(super) fn begin_probe(&mut self, key: &str, now: u64) -> Option<bool> {
        if self.cooldown_secs == 0 {
            return Some(false);
        }
        self.reload();
        let Some(until) = self.degraded.get_mut(key) else {
            return Some(false);
        };
        if now < *until {
            return None;
        }
        *until = now.saturating_add(PROBE_LEASE_SECS.min(self.cooldown_secs));
        Some(true)
    }
    pub(super) fn record(&mut self, key: &str, half_open: bool, out: AttemptOutcome, now: u64) {
        if self.cooldown_secs == 0 {
            return;
        }
        self.reload();
        let trip = match out {
            AttemptOutcome::Parsed(..) => {
                self.streaks.remove(key);
                if self.degraded.remove(key).is_some() {
                    self.save(now);
                }
                false
            }
            AttemptOutcome::HardUnavailable => true,
            AttemptOutcome::NonRetryable | AttemptOutcome::Retryable => {
                let s = self.streaks.entry(key.into()).or_default();
                *s = s.saturating_add(1);
                half_open || *s >= SOFT_TRIP_STREAK
            }
        };
        if trip {
            self.streaks.remove(key);
            self.degraded
                .insert(key.into(), now.saturating_add(self.cooldown_secs));
            self.save(now);
        }
    }
}

fn global_cooldowns() -> &'static Mutex<CooldownTracker> {
    static TRACKER: OnceLock<Mutex<CooldownTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| {
        let path = [
            ("SPAWN_AXIS_CLASSIFIER_STATE_FILE", ""),
            ("XDG_STATE_HOME", "spawn/axis-classifier-cooldown.json"),
            ("HOME", ".local/state/spawn/axis-classifier-cooldown.json"),
        ]
        .into_iter()
        .find_map(|(k, rel)| {
            let base = PathBuf::from(env_value(k)?.trim().to_string());
            base.is_absolute()
                .then(|| if rel.is_empty() { base } else { base.join(rel) })
        });
        let secs = env_value("SPAWN_AXIS_CLASSIFIER_COOLDOWN_SECS")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_COOLDOWN_SECS);
        Mutex::new(CooldownTracker::new(path, secs))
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
    HardUnavailable,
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
            401..=404 => AttemptOutcome::HardUnavailable,
            408 | 429 | 500..=599 => AttemptOutcome::Retryable,
            _ => AttemptOutcome::NonRetryable,
        };
    }
    match exit_code {
        Some(28 | 35 | 52 | 55 | 56) => AttemptOutcome::Retryable,
        Some(6 | 7 | 60) => AttemptOutcome::HardUnavailable,
        _ => AttemptOutcome::NonRetryable,
    }
}

pub(super) fn run_with_retry<F>(
    max_budget: Duration,
    backoffs: &[Duration],
    mut attempt_fn: F,
) -> AttemptOutcome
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
            AttemptOutcome::Retryable => {
                let Some(&delay) = backoffs.get(attempt) else {
                    break;
                };
                if start.elapsed() + delay + MIN_RETRY_WINDOW > max_budget {
                    break;
                }
                std::thread::sleep(delay);
            }
            done => return done,
        }
    }
    AttemptOutcome::NonRetryable
}

pub(super) fn call_llm_classifier_with_policy(
    ep: &EndpointConfig,
    brief: &str,
    max_budget: Duration,
    backoffs: &[Duration],
) -> AttemptOutcome {
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    if ep.token.is_empty() || ep.token.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return AttemptOutcome::HardUnavailable;
    }
    let cfg_path = std::env::temp_dir().join(format!(
        "spawn-axis-{}-{}.cfg",
        std::process::id(),
        now_dur().as_nanos()
    ));
    let escaped = zeroize::Zeroizing::new(ep.token.replace('\\', "\\\\").replace('"', "\\\""));
    let cfg = zeroize::Zeroizing::new(format!(
        "header = \"Content-Type: application/json\"\n\
         header = \"anthropic-version: 2023-06-01\"\n\
         header = \"x-api-key: {e}\"\n\
         header = \"Authorization: Bearer {e}\"\n",
        e = escaped.as_str()
    ));
    if !create_private(&cfg_path, cfg.as_bytes()) {
        return AttemptOutcome::NonRetryable;
    }
    let _guard = TempGuard(cfg_path.clone());

    let Ok(body) = serde_json::to_vec(&json!({
        "model": ep.model,
        "max_tokens": 2048,
        "system": SYSTEM_PROMPT,
        "messages": [{"role": "user", "content": brief}],
    })) else {
        return AttemptOutcome::NonRetryable;
    };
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

pub(super) fn run_endpoint_chain<C>(
    endpoints: &[EndpointConfig],
    tracker: &Mutex<CooldownTracker>,
    now: u64,
    mut call: C,
) -> Option<(TaskDifficulty, TaskUrgency, String)>
where
    C: FnMut(&EndpointConfig, Duration) -> AttemptOutcome,
{
    let start = Instant::now();
    for ep in endpoints {
        let rem = CHAIN_TOTAL_BUDGET.saturating_sub(start.elapsed());
        if rem < Duration::from_secs(1) {
            break;
        }
        let key = endpoint_key(&ep.base_url, &ep.model);
        let Some(ho) = tracker
            .lock()
            .map_or(Some(false), |mut t| t.begin_probe(&key, now))
        else {
            continue;
        };
        let out = call(ep, rem.min(TOTAL_BUDGET));
        if let Ok(mut t) = tracker.lock() {
            t.record(&key, ho, out, now);
        }
        if let AttemptOutcome::Parsed(d, u) = out {
            return Some((d, u, ep.model.clone()));
        }
    }
    None
}

fn rule_fallback(brief: &str) -> AxisClassification {
    AxisClassification {
        difficulty: classify_difficulty(brief).difficulty,
        urgency: classify_urgency(brief),
        source: ClassifierSource::RuleTwoAxis {},
    }
}

pub(crate) fn classify_rules_only(brief: &str) -> AxisClassification {
    rule_fallback(brief)
}

/// Confidence-gated two-tier cascade: high-margin briefs take Layer-0 `CompiledFastPath`
/// (`<0.02ms`, 0 tokens), while ambiguous/zero-signal/conflicting briefs escalate to Layer-2 LLM.
pub(crate) fn classify_cascade(brief: &str, force_llm: bool) -> AxisClassification {
    let fp = classify_axes_fast_path(brief);
    if fp.high_confidence {
        return AxisClassification {
            difficulty: fp.difficulty,
            urgency: fp.urgency,
            source: ClassifierSource::CompiledFastPath {},
        };
    }
    classify_task_axes(brief, force_llm)
}

/// Classify a task brief for live dispatch (`rules` | `cascade` | `llm` | unset/`auto` -> cascade if configured else rules).
pub(crate) fn classify_for_dispatch(brief: &str) -> AxisClassification {
    match env_value("SPAWN_AXIS_CLASSIFIER_MODE")
        .as_deref()
        .map(str::trim)
    {
        Some("rules") => rule_fallback(brief),
        Some("cascade") => classify_cascade(brief, true),
        Some("llm") => classify_task_axes(brief, true),
        _ => classify_cascade(brief, false),
    }
}

/// Zero-secret status snapshot of `SemanticAxisClassifier` for `/api/grading` & `diagnose`.
pub(crate) fn status_snapshot() -> Value {
    let raw = env_value("SPAWN_AXIS_CLASSIFIER_MODE").map(|s| s.trim().to_ascii_lowercase());
    let mode = raw.as_deref().filter(|s| !s.is_empty()).unwrap_or("auto");
    let eps = if mode == "rules" {
        vec![]
    } else {
        load_endpoints(matches!(mode, "llm" | "cascade"))
    };
    let keys: Vec<_> = eps
        .iter()
        .map(|e| endpoint_key(&e.base_url, &e.model))
        .collect();
    let cooling = if eps.is_empty() {
        0
    } else {
        global_cooldowns().lock().map_or(0, |mut t| {
            if t.cooldown_secs == 0 {
                return 0;
            }
            t.reload();
            let now = now_dur().as_secs();
            keys.iter()
                .filter(|k| t.degraded.get(k.as_str()).is_some_and(|&u| now < u))
                .count()
        })
    };
    let eff = match (eps.len(), cooling) {
        (0, _) => "rule-two-axis",
        (n, c) if c >= n => "degraded_to_rules",
        _ if mode == "llm" => "llm-two-axis",
        _ => "cascade-compiled-llm",
    };
    json!({"mode": mode, "effective_method": eff, "configured_endpoints": eps.len(), "cooling_endpoints": cooling, "primary_model": eps.first().map(|e| e.model.as_str())})
}

/// Classify a task brief into `(difficulty, urgency)` across ordered endpoints with
/// 1-hour persistent cooldown and deterministic fail-open fallback to `rule-two-axis`.
pub(crate) fn classify_task_axes(brief: &str, force_llm: bool) -> AxisClassification {
    let eps = load_endpoints(force_llm);
    let backoffs = RETRY_BACKOFF_MS.map(Duration::from_millis);
    run_endpoint_chain(&eps, global_cooldowns(), now_dur().as_secs(), |ep, b| {
        call_llm_classifier_with_policy(ep, brief, b, &backoffs)
    })
    .map_or_else(
        || rule_fallback(brief),
        |(difficulty, urgency, model)| AxisClassification {
            difficulty,
            urgency,
            source: ClassifierSource::LlmTwoAxis { model },
        },
    )
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;
    use std::collections::HashMap;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "spawn-classifier-test-{tag}-{}-{}",
                std::process::id(),
                now_dur().as_nanos()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn settings(&self, name: &str, url: &str) -> String {
            let path = self.0.join(name);
            let body = json!({"env": {
                "ANTHROPIC_BASE_URL": url,
                "ANTHROPIC_AUTH_TOKEN": "test-token"
            }});
            fs::write(&path, body.to_string()).expect("write settings");
            path.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn default_force_llm_prefers_ark_then_seed_fallback() {
        let tmp = TempDir::new("order");
        let ark = tmp.settings("ark.json", "http://ark.local/");
        let seed = tmp.settings("seed.json", "https://seed.local");
        assert!(load_endpoints_from(false, no_env, &ark, &seed).is_empty());
        let eps = load_endpoints_from(true, no_env, &ark, &seed);
        let models: Vec<_> = eps.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, [ARK_MODEL, SEED_MODEL]);
        assert_eq!(eps[0].base_url, "http://ark.local");
        assert_eq!(eps[1].base_url, "https://seed.local");
        assert_eq!(eps[0].token.as_str(), "test-token");
    }

    #[test]
    fn missing_settings_files_are_skipped() {
        let tmp = TempDir::new("missing");
        let missing_ark = tmp
            .0
            .join("missing-ark.json")
            .to_string_lossy()
            .into_owned();
        let missing_seed = tmp
            .0
            .join("missing-seed.json")
            .to_string_lossy()
            .into_owned();
        assert!(load_endpoints_from(true, no_env, &missing_ark, &missing_seed).is_empty());
        let seed = tmp.settings("seed.json", "https://seed.local");
        let only_seed = load_endpoints_from(true, no_env, &missing_ark, &seed);
        let models: Vec<_> = only_seed.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, [SEED_MODEL]);
        let ark = tmp.settings("ark.json", "http://ark.local");
        let only_ark = load_endpoints_from(true, no_env, &ark, &missing_seed);
        let models: Vec<_> = only_ark.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(models, [ARK_MODEL]);
    }

    #[test]
    fn explicit_env_overrides_default_settings() {
        let tmp = TempDir::new("override");
        let ark = tmp.settings("ark.json", "http://ark.local");
        let seed = tmp.settings("seed.json", "https://seed.local");
        let mut vars = HashMap::new();
        vars.insert(
            "SPAWN_AXIS_CLASSIFIER_BASE_URL".to_string(),
            "http://override.local/".to_string(),
        );
        vars.insert(
            "SPAWN_AXIS_CLASSIFIER_TOKEN".to_string(),
            "override-token".to_string(),
        );
        vars.insert(
            "SPAWN_AXIS_CLASSIFIER_MODEL".to_string(),
            "custom-model".to_string(),
        );
        let env = |k: &str| vars.get(k).cloned();
        let eps = load_endpoints_from(true, env, &ark, &seed);
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].base_url, "http://override.local");
        assert_eq!(eps[0].model, "custom-model");
        assert_eq!(eps[0].token.as_str(), "override-token");

        let mut vars = HashMap::new();
        vars.insert("SPAWN_AXIS_CLASSIFIER_SETTINGS".to_string(), ark);
        let env = |k: &str| vars.get(k).cloned();
        let eps = load_endpoints_from(true, env, "http://unused-ark.invalid", &seed);
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].model, ARK_MODEL);
        assert_eq!(eps[0].base_url, "http://ark.local");
    }
}
