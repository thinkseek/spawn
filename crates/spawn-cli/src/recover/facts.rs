//! Recovery config, credentials probe, wire names, persisted facts/records/rows, and in-memory loop state.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value, json};
use spawn_core::event::EndCause;
use spawn_core::port::TerminalServer;
use spawn_postgres::PostgresStore;

use super::{Cause, KEY_PREFIX, Path};
use crate::disk;

// --- Config ---

pub(crate) const MODEL_RETRIES_MAX: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) resume_backoff: i64,
    pub(crate) model_backoff: i64,
    pub(crate) auth_retry: i64,
    pub(crate) probe: i64,
    pub(crate) model_retries: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            resume_backoff: 10_000,
            model_backoff: 60_000,
            auth_retry: 1_800_000,
            probe: 10_000,
            model_retries: 3,
        }
    }
}

impl Config {
    pub(crate) fn from_env() -> Result<Self, String> {
        let secs = |name: &str, def: i64| {
            crate::config::env_value(name)
                .and_then(|t| t.trim().parse::<i64>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(def)
                .saturating_mul(1000)
        };
        Ok(Self {
            resume_backoff: secs("SPAWN_RECOVER_BACKOFF_SECS", 10),
            model_backoff: secs("SPAWN_RECOVER_MODEL_BACKOFF_SECS", 60),
            auth_retry: secs("SPAWN_RECOVER_AUTH_RETRY_SECS", 1800),
            probe: secs("SPAWN_RECOVER_PROBE_SECS", 10),
            model_retries: model_retries(
                crate::config::env_value("SPAWN_RECOVER_MODEL_RETRIES").as_deref(),
            )?,
        })
    }
}

pub(crate) fn model_retries(value: Option<&str>) -> Result<u32, String> {
    let Some(text) = value else {
        return Ok(Config::default().model_retries);
    };
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|r| (1..=MODEL_RETRIES_MAX).contains(r))
        .ok_or_else(|| {
            format!(
                "SPAWN_RECOVER_MODEL_RETRIES must be a whole number from 1 to {MODEL_RETRIES_MAX}, not {text:?}"
            )
        })
}

// --- Credentials ---

pub(crate) fn credentials_path() -> Option<String> {
    resolve_credentials_path(crate::config::env_value)
}

pub(super) fn resolve_credentials_path(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    let nonempty = |n: &str| lookup(n).filter(|v| !v.is_empty());
    match crate::runtime::claude_config_dir(nonempty) {
        Ok(Some(dir)) => Some(format!("{dir}/.credentials.json")),
        Ok(None) | Err(_) => nonempty("HOME").map(|h| format!("{h}/.claude/.credentials.json")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub(crate) path: String,
    pub(crate) mtime_ms: i64,
    pub(crate) size: u64,
}

impl Credentials {
    pub(crate) fn read(path: &str) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ms = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok()?;
        Some(Self {
            path: path.to_string(),
            mtime_ms,
            size: meta.len(),
        })
    }

    pub(crate) fn json(&self) -> Value {
        json!({"path": self.path, "mtime_ms": self.mtime_ms, "size": self.size})
    }
}

// --- Wire Names ---

pub(crate) trait CauseExt {
    fn name(self) -> &'static str;
    fn path(self) -> Path;
}

impl CauseExt for Cause {
    fn name(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Crashed => "crashed",
            Self::MemoryLimit => "memory_limit",
            Self::ContextExhausted => "context_exhausted",
            Self::ModelUnavailable => "model_unavailable",
            Self::ModelAuth => "model_auth",
            Self::ModelError => "model_error",
            Self::HostRestart => "host_restart",
            Self::DatabaseUnavailable => "database_unavailable",
            Self::DiskFull => "disk_full",
            Self::Budget => "budget",
            Self::Stopped => "stopped",
            Self::Restarted => "restarted",
            Self::Reassigned => "reassigned",
        }
    }

    fn path(self) -> Path {
        match self {
            Self::Exited | Self::Crashed | Self::MemoryLimit | Self::HostRestart => Path::Resume,
            Self::ContextExhausted | Self::Budget => Path::Handoff,
            Self::ModelUnavailable
            | Self::ModelAuth
            | Self::DatabaseUnavailable
            | Self::DiskFull => Path::Wait,
            Self::ModelError | Self::Stopped | Self::Restarted | Self::Reassigned => Path::Final,
        }
    }
}

pub(crate) trait PathExt {
    fn name(self) -> &'static str;
}

impl PathExt for Path {
    fn name(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Handoff => "handoff",
            Self::Wait => "wait",
            Self::Final => "final",
        }
    }
}

// --- Facts ---

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Turn {
    pub(crate) event_id: i64,
    #[serde(default)]
    pub(crate) at_ms: i64,
    #[serde(default)]
    pub(crate) status: Option<i64>,
    #[serde(default, rename = "kind")]
    pub(crate) error_kind: Option<String>,
    #[serde(default, rename = "text")]
    pub(crate) text: String,
}

fn is_context_overflow(status: Option<i64>, kind: &str, text: &str) -> bool {
    kind == "context_length_exceeded"
        || text.contains("prompt is too long")
        || text.contains("maximum context length")
        || text.contains("context_length_exceeded")
        || text.contains("context length exceeded")
        || text.contains("exceeds the context")
        || (status == Some(400)
            && (text.contains("context length")
                || text.contains("context window")
                || text.contains("too many tokens")))
}

impl Turn {
    pub(crate) fn cause(&self) -> Option<Cause> {
        let text = self.text.to_lowercase();
        let kind = self.error_kind.as_deref().unwrap_or_default();
        if matches!(self.status, Some(401 | 403))
            || kind == "authentication_failed"
            || text.contains("/login")
        {
            Some(Cause::ModelAuth)
        } else if is_context_overflow(self.status, kind, &text) {
            Some(Cause::ContextExhausted)
        } else if matches!(self.status, Some(529 | 503 | 500 | 429))
            || matches!(kind, "overloaded" | "rate_limit" | "server_error")
            || self.status.is_none()
        {
            Some(Cause::ModelUnavailable)
        } else {
            None
        }
    }

    pub(crate) fn model_error(&self) -> bool {
        self.cause().is_none()
    }

    pub(crate) fn evidence(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("event_id".to_string(), json!(self.event_id));
        m.insert("status".to_string(), json!(self.status));
        m.insert("error".to_string(), json!(self.error_kind));
        m.insert(
            "text".to_string(),
            json!(crate::deliver::one_line(&self.text, 600)),
        );
        m
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ToolFailure {
    pub(crate) event_id: i64,
    #[serde(default)]
    pub(crate) at_ms: i64,
    #[serde(default)]
    pub(crate) text: String,
}

impl ToolFailure {
    pub(crate) fn cause(&self) -> Option<Cause> {
        let t = self.text.to_lowercase();
        (t.contains("enospc") || t.contains("disk is full") || t.contains("no space left"))
            .then_some(Cause::DiskFull)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedEndCause {
    Exited,
    Stopped,
    Lost,
    MemoryLimit,
}

impl From<EndCause> for RecordedEndCause {
    fn from(c: EndCause) -> Self {
        match c {
            EndCause::Exited => Self::Exited,
            EndCause::Stopped => Self::Stopped,
            EndCause::Lost => Self::Lost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub(crate) event_id: i64,
    pub(crate) ended_at_ms: i64,
    pub(crate) cause: RecordedEndCause,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExecutionState {
    Running,
    Ended(End),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopAction {
    Stop,
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Stop {
    pub(crate) command_id: i64,
    #[serde(default)]
    pub(crate) principal: String,
    #[serde(default)]
    pub(crate) key: String,
    pub(crate) action: StopAction,
    #[serde(default)]
    pub(crate) created_at_ms: i64,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

impl Stop {
    pub(crate) fn ours(&self) -> bool {
        self.key.starts_with(KEY_PREFIX)
    }

    pub(crate) fn cancelled_task(&self) -> bool {
        self.principal == crate::dispatch::DISPATCHER && self.key.starts_with("cancel-stop-")
    }

    pub(crate) fn reached(&self) -> bool {
        self.succeeded != Some(false)
            || self
                .error
                .as_deref()
                .is_some_and(|e| e.contains(spawn_core::bridge::MAY_HAVE_TYPED))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopKind {
    Other,
    CancelledTask,
    Restarted {
        task: i64,
        n: i64,
    },
    Reassigned {
        task: i64,
        to_task: i64,
        to_session: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopFact<'a> {
    pub(crate) stop: &'a Stop,
    pub(crate) kind: StopKind,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Facts<'a> {
    pub(crate) end: Option<&'a End>,
    pub(crate) stop: Option<StopFact<'a>>,
    pub(crate) over_budget: Option<&'a Value>,
    pub(crate) memory: Option<&'a Value>,
    pub(crate) terminal_server_gone: bool,
    pub(crate) disk: Option<&'a disk::Reading>,
    pub(crate) outage: Option<&'a Outage>,
    pub(crate) model_error: Option<&'a Turn>,
    pub(crate) retired: bool,
}

impl Facts<'_> {
    pub(crate) fn task_cancelled(&self) -> bool {
        matches!(
            self.stop,
            Some(StopFact {
                kind: StopKind::CancelledTask,
                ..
            })
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outage {
    pub(crate) from_ms: i64,
    pub(crate) to_ms: i64,
    pub(crate) failed_passes: u32,
    pub(crate) error: String,
}

impl Outage {
    pub(crate) fn evidence(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("from_ms".to_string(), json!(self.from_ms));
        m.insert("to_ms".to_string(), json!(self.to_ms));
        m.insert("failed_passes".to_string(), json!(self.failed_passes));
        m.insert(
            "error".to_string(),
            json!(crate::deliver::one_line(&self.error, 300)),
        );
        m
    }
}

// --- Records & Commands ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoverySchedule {
    Resume { due_ms: i64 },
    Handoff { due_ms: i64 },
    Wait { due_ms: i64 },
    Final,
}

impl RecoverySchedule {
    pub(crate) fn path(self) -> Path {
        match self {
            Self::Resume { .. } => Path::Resume,
            Self::Handoff { .. } => Path::Handoff,
            Self::Wait { .. } => Path::Wait,
            Self::Final => Path::Final,
        }
    }

    pub(crate) fn due_ms(self) -> Option<i64> {
        match self {
            Self::Resume { due_ms } | Self::Handoff { due_ms } | Self::Wait { due_ms } => {
                Some(due_ms)
            }
            Self::Final => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedSchedule {
    Explicit(RecoverySchedule),
    Legacy {
        path: Option<Path>,
        due_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interrupted {
    pub(crate) event_id: i64,
    pub(crate) at_ms: i64,
    pub(crate) cause: Cause,
    pub(crate) schedule: RecordedSchedule,
    pub(crate) attempt: u32,
    pub(crate) fact_event_id: i64,
    pub(crate) evidence: Value,
}

impl Interrupted {
    pub(crate) fn explicit_path(&self) -> Option<Path> {
        match self.schedule {
            RecordedSchedule::Explicit(s) => Some(s.path()),
            RecordedSchedule::Legacy { path, .. } => path,
        }
    }

    pub(crate) fn effective_path(&self) -> Path {
        match self.schedule {
            RecordedSchedule::Explicit(s) => s.path(),
            RecordedSchedule::Legacy { path, .. } => path.unwrap_or_else(|| self.cause.path()),
        }
    }

    pub(crate) fn due_ms(&self) -> Option<i64> {
        match self.schedule {
            RecordedSchedule::Explicit(s) => s.due_ms(),
            RecordedSchedule::Legacy { due_ms, .. } => due_ms,
        }
    }

    pub(crate) fn is_cancelled_stop(&self) -> bool {
        self.cause == Cause::Stopped && self.evidence["task_cancelled"].as_bool() == Some(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recorded {
    Interrupted(Interrupted),
    Cleared { event_id: i64, at_ms: i64 },
}

impl<'de> Deserialize<'de> for Recorded {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            event_id: i64,
            #[serde(default)]
            at_ms: i64,
            record: Value,
        }
        #[derive(Deserialize)]
        struct Payload {
            cause: Cause,
            #[serde(default)]
            path: Option<Path>,
            attempt: u32,
            #[serde(default)]
            due_ms: Option<i64>,
            #[serde(default)]
            fact_event_id: i64,
            #[serde(default)]
            evidence: Value,
        }
        let raw = Raw::deserialize(deserializer)?;
        let kind = raw
            .record
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| de::Error::custom("recovery record is missing string field `type`"))?;
        match kind {
            "execution.cleared" => Ok(Self::Cleared {
                event_id: raw.event_id,
                at_ms: raw.at_ms,
            }),
            "execution.interrupted" => {
                let p: Payload = serde_json::from_value(raw.record).map_err(de::Error::custom)?;
                if p.attempt < 1 {
                    return Err(de::Error::custom(
                        "execution.interrupted requires attempt >= 1",
                    ));
                }
                let schedule = match (p.path, p.due_ms) {
                    (Some(Path::Final), None) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Final)
                    }
                    (Some(Path::Final), Some(_)) => {
                        return Err(de::Error::custom(
                            "final execution.interrupted cannot carry due_ms",
                        ));
                    }
                    (Some(Path::Resume), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Resume { due_ms })
                    }
                    (Some(Path::Handoff), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms })
                    }
                    (Some(Path::Wait), Some(due_ms)) => {
                        RecordedSchedule::Explicit(RecoverySchedule::Wait { due_ms })
                    }
                    (path, due_ms) => RecordedSchedule::Legacy { path, due_ms },
                };
                Ok(Self::Interrupted(Interrupted {
                    event_id: raw.event_id,
                    at_ms: raw.at_ms,
                    cause: p.cause,
                    schedule,
                    attempt: p.attempt,
                    fact_event_id: p.fact_event_id,
                    evidence: p.evidence,
                }))
            }
            other => Err(de::Error::custom(format!(
                "unexpected recovery record type `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SentOutcome {
    Pending,
    Cancelled { finished_at_ms: i64 },
    Succeeded { finished_at_ms: i64 },
    Failed { finished_at_ms: i64 },
}

impl SentOutcome {
    pub(crate) fn is_failed(self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub(crate) fn finished_at_ms(self) -> Option<i64> {
        match self {
            Self::Pending => None,
            Self::Cancelled { finished_at_ms }
            | Self::Succeeded { finished_at_ms }
            | Self::Failed { finished_at_ms } => Some(finished_at_ms),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sent {
    pub(crate) key: String,
    pub(crate) created_at_ms: i64,
    pub(crate) outcome: SentOutcome,
}

impl<'de> Deserialize<'de> for Sent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            key: String,
            #[serde(default)]
            created_at_ms: i64,
            #[serde(default)]
            finished_at_ms: Option<i64>,
            #[serde(default)]
            succeeded: Option<bool>,
        }
        let r = Raw::deserialize(deserializer)?;
        let outcome = match (r.finished_at_ms, r.succeeded) {
            (None, None) => SentOutcome::Pending,
            (None, Some(_)) => {
                return Err(de::Error::custom(
                    "pending command cannot carry a succeeded outcome without finished_at_ms",
                ));
            }
            (Some(finished_at_ms), None) => SentOutcome::Cancelled { finished_at_ms },
            (Some(finished_at_ms), Some(true)) => SentOutcome::Succeeded { finished_at_ms },
            (Some(finished_at_ms), Some(false)) => SentOutcome::Failed { finished_at_ms },
        };
        Ok(Self {
            key: r.key,
            created_at_ms: r.created_at_ms,
            outcome,
        })
    }
}

// --- Store Rows ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Execution {
    pub(crate) id: String,
    pub(crate) engine: Option<String>,
    pub(crate) model_label: Option<String>,
    pub(crate) started_at_ms: i64,
    pub(crate) workspace: Option<String>,
    pub(crate) terminal_server: Option<TerminalServer>,
    pub(crate) state: ExecutionState,
}

impl Execution {
    pub(crate) fn is_live(&self) -> bool {
        matches!(self.state, ExecutionState::Running)
    }

    pub(crate) fn end(&self) -> Option<&End> {
        match &self.state {
            ExecutionState::Running => None,
            ExecutionState::Ended(e) => Some(e),
        }
    }
}

impl<'de> Deserialize<'de> for Execution {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            #[serde(default)]
            engine: Option<String>,
            #[serde(default)]
            model_label: Option<String>,
            #[serde(default)]
            started_at_ms: i64,
            #[serde(default)]
            ended_at_ms: Option<i64>,
            #[serde(default)]
            cause: Option<RecordedEndCause>,
            #[serde(default)]
            exit_code: Option<i32>,
            #[serde(default)]
            signal: Option<i32>,
            #[serde(default)]
            evidence: Option<String>,
            #[serde(default)]
            workspace: Option<String>,
            #[serde(default)]
            end_event_id: Option<i64>,
            #[serde(default)]
            terminal_server: Option<TerminalServer>,
        }
        let r = Raw::deserialize(deserializer)?;
        let state = match r.ended_at_ms {
            None => {
                if r.cause.is_some()
                    || r.exit_code.is_some()
                    || r.signal.is_some()
                    || r.evidence.is_some()
                    || r.end_event_id.is_some()
                {
                    return Err(de::Error::custom(
                        "running execution cannot carry execution.ended fields",
                    ));
                }
                ExecutionState::Running
            }
            Some(ended_at_ms) => ExecutionState::Ended(End {
                event_id: r.end_event_id.filter(|&id| id > 0).ok_or_else(|| {
                    de::Error::custom("ended execution requires positive end_event_id")
                })?,
                ended_at_ms,
                cause: r.cause.ok_or_else(|| {
                    de::Error::custom("ended execution is missing execution.ended cause")
                })?,
                exit_code: r.exit_code,
                signal: r.signal,
                evidence: r.evidence,
            }),
        };
        Ok(Self {
            id: r.id,
            engine: r.engine,
            model_label: r.model_label,
            started_at_ms: r.started_at_ms,
            workspace: r.workspace,
            terminal_server: r.terminal_server,
            state,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FactsRow {
    pub(crate) session_id: String,
    pub(crate) agent_id: String,
    #[serde(default)]
    pub(crate) execution: Option<Execution>,
    #[serde(default)]
    pub(crate) native_session_id: Option<String>,
    #[serde(default)]
    pub(crate) turns: Vec<Turn>,
    #[serde(default)]
    pub(crate) failed_tools: Vec<ToolFailure>,
    #[serde(default)]
    pub(crate) progress: Progress,
    #[serde(default)]
    pub(crate) stops: Vec<Stop>,
    #[serde(default)]
    pub(crate) records: Vec<Recorded>,
    #[serde(default)]
    pub(crate) commands: Vec<Sent>,
    #[serde(default)]
    pub(crate) executions: Vec<Executed>,
    #[serde(default)]
    pub(crate) head: Option<String>,
    #[serde(default)]
    pub(crate) over_budget: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Candidate {
    pub(super) session_id: String,
    pub(super) agent_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Executed {
    pub(crate) id: String,
    pub(crate) started_at_ms: i64,
    pub(crate) ended_at_ms: Option<i64>,
    pub(crate) progress: bool,
    pub(crate) key: String,
    pub(crate) last_cause: Option<Cause>,
}

impl<'de> Deserialize<'de> for Executed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            started_at_ms: i64,
            #[serde(default)]
            ended_at_ms: Option<i64>,
            #[serde(default)]
            duration_ms: Option<i64>,
            #[serde(default)]
            progress: bool,
            #[serde(default)]
            key: String,
            #[serde(default)]
            last_cause: Option<Cause>,
        }
        let r = Raw::deserialize(deserializer)?;
        if r.ended_at_ms.is_none() && r.duration_ms.is_some() {
            return Err(de::Error::custom(
                "running executed entry cannot carry duration_ms",
            ));
        }
        Ok(Self {
            id: r.id,
            started_at_ms: r.started_at_ms,
            ended_at_ms: r.ended_at_ms,
            progress: r.progress,
            key: r.key,
            last_cause: r.last_cause,
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Progress {
    #[serde(default)]
    pub(crate) event_id: i64,
    #[serde(default)]
    pub(crate) at_ms: i64,
}

// --- Loop State ---

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum LoopStart {
    #[default]
    Pending,
    Recorded {
        earlier_boot_id: Option<String>,
    },
}

#[derive(Debug, Default)]
pub(crate) struct Recovery {
    pub(super) start: LoopStart,
    pub(super) outage: Option<Outage>,
    pub(super) probes: BTreeMap<String, i64>,
    pub(super) open_waits: bool,
    pub(super) pending_due: Option<i64>,
}

impl Recovery {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn earlier_boot_id(&self) -> Option<&str> {
        match &self.start {
            LoopStart::Pending => None,
            LoopStart::Recorded { earlier_boot_id } => earlier_boot_id.as_deref(),
        }
    }

    pub(crate) fn failed(&mut self, now_ms: i64, error: &str) {
        match &mut self.outage {
            Some(o) => o.failed_passes = o.failed_passes.saturating_add(1),
            None => {
                self.outage = Some(Outage {
                    from_ms: now_ms,
                    to_ms: now_ms,
                    failed_passes: 1,
                    error: error.to_string(),
                });
            }
        }
    }

    pub(crate) fn outage_pending(&self) -> bool {
        self.outage.is_some()
    }

    pub(crate) fn next_due(&self, probe_ms: i64, now_ms: i64) -> Option<i64> {
        let probe = self.open_waits.then(|| now_ms.saturating_add(probe_ms));
        let outage = self.outage.is_some().then_some(now_ms);
        [probe, self.pending_due, outage]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn hold_until(&mut self, due: i64) {
        self.pending_due = Some(self.pending_due.map_or(due, |h| h.min(due)));
    }

    pub(crate) fn clearing(&self, now_ms: i64) -> Option<Outage> {
        self.outage.as_ref().map(|o| Outage {
            to_ms: now_ms,
            ..o.clone()
        })
    }

    pub(super) fn record_start(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<(), String> {
        if matches!(self.start, LoopStart::Recorded { .. }) {
            return Ok(());
        }
        let earlier_boot_id = store
            .loop_started()
            .map_err(|e| e.to_string())?
            .and_then(|e| e["boot_id"].as_str().map(str::to_string));
        store
            .host_record(&json!({
                "type": "host.loop_started", "boot_id": boot_id(), "started_at_ms": now_ms,
            }))
            .map_err(|e| format!("host.loop_started: {e}"))?;
        self.start = LoopStart::Recorded { earlier_boot_id };
        Ok(())
    }
}

pub(super) fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_or_else(|_| "unknown".to_string(), |id| id.trim().to_string())
}
