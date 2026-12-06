//! The facts, as the store returns them: one session's row
//! (`spawn_postgres::RECOVERY_FACTS`), its latest execution and every
//! execution before it.

use serde::{Deserialize, Deserializer, de};
use serde_json::Value;
use spawn_core::port::TerminalServer;

use super::Cause;
use super::facts::{End, ExecutionState, RecordedEndCause, Stop, ToolFailure, Turn};
use super::records::{Recorded, Sent};

/// The session's latest execution from `RECOVERY_FACTS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Execution {
    pub(crate) id: String,
    pub(crate) engine: Option<String>,
    pub(crate) model_label: Option<String>,
    pub(crate) started_at_ms: i64,
    pub(crate) workspace: Option<String>,
    /// The terminal server its terminal started on, as the Bridge recorded
    /// it (`execution.terminal_started`): none for an execution started
    /// before it was kept, or whose record failed.
    pub(crate) terminal_server: Option<TerminalServer>,
    pub(crate) state: ExecutionState,
}

impl Execution {
    pub(crate) fn is_live(&self) -> bool {
        matches!(self.state, ExecutionState::Running)
    }

    /// The end, as the classification reads it.
    pub(crate) fn end(&self) -> Option<&End> {
        match &self.state {
            ExecutionState::Running => None,
            ExecutionState::Ended(end) => Some(end),
        }
    }
}

#[derive(Deserialize)]
struct RawExecution {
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

impl<'de> Deserialize<'de> for Execution {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawExecution::deserialize(deserializer)?;
        let state = match raw.ended_at_ms {
            None => {
                if raw.cause.is_some()
                    || raw.exit_code.is_some()
                    || raw.signal.is_some()
                    || raw.evidence.is_some()
                    || raw.end_event_id.is_some()
                {
                    return Err(de::Error::custom(
                        "running execution cannot carry execution.ended fields",
                    ));
                }
                ExecutionState::Running
            }
            Some(ended_at_ms) => {
                let cause = raw.cause.ok_or_else(|| {
                    de::Error::custom("ended execution is missing execution.ended cause")
                })?;
                let event_id = raw.end_event_id.filter(|id| *id > 0).ok_or_else(|| {
                    de::Error::custom("ended execution requires positive end_event_id")
                })?;
                ExecutionState::Ended(End {
                    event_id,
                    ended_at_ms,
                    cause,
                    exit_code: raw.exit_code,
                    signal: raw.signal,
                    evidence: raw.evidence,
                })
            }
        };
        Ok(Self {
            id: raw.id,
            engine: raw.engine,
            model_label: raw.model_label,
            started_at_ms: raw.started_at_ms,
            workspace: raw.workspace,
            terminal_server: raw.terminal_server,
            state,
        })
    }
}

/// One session's facts (`spawn_postgres::RECOVERY_FACTS`).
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
    /// Every `tool.failed` of the execution, oldest first: a full disk shows
    /// here and nowhere else while the engine waits at its prompt.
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
    /// Every execution of the session, oldest first ([`Executed`]): the
    /// resume rule counts the ones a revival started that died young.
    #[serde(default)]
    pub(crate) executions: Vec<Executed>,
    #[serde(default)]
    pub(crate) head: Option<String>,
    #[serde(default)]
    pub(crate) over_budget: Option<Value>,
}

/// A session the recovery looks at (`spawn_postgres::RECOVERY_SESSIONS`).
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Candidate {
    pub(super) session_id: String,
    pub(super) agent_id: String,
}

/// One execution of a session, as the resume rule reads it: when it ran,
/// whether a revival started it, and whether it made any progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Executed {
    pub(crate) id: String,
    pub(crate) started_at_ms: i64,
    pub(crate) ended_at_ms: Option<i64>,
    /// A tool call completed or a turn ended after it started.
    pub(crate) progress: bool,
    /// The key of the command that started it: a revival's when it starts
    /// with [`KEY_PREFIX`](super::KEY_PREFIX).
    pub(crate) key: String,
    /// The cause of the latest interruption the recovery recorded for it,
    /// if any: an execution that ended on a transient model error reads
    /// [`Cause::ModelUnavailable`] ([`model_resumes`](super::schedule::model_resumes)).
    pub(crate) last_cause: Option<Cause>,
}

#[derive(Deserialize)]
struct RawExecuted {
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

impl<'de> Deserialize<'de> for Executed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawExecuted::deserialize(deserializer)?;
        if raw.ended_at_ms.is_none() && raw.duration_ms.is_some() {
            return Err(de::Error::custom(
                "running executed entry cannot carry duration_ms",
            ));
        }
        Ok(Self {
            id: raw.id,
            started_at_ms: raw.started_at_ms,
            ended_at_ms: raw.ended_at_ms,
            progress: raw.progress,
            key: raw.key,
            last_cause: raw.last_cause,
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
