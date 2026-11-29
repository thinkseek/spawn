//! The facts a cause is told from: failed turns and tool calls, the
//! engine's end, the Stops into the session, and a database outage.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use spawn_core::event::EndCause;

use super::{Cause, KEY_PREFIX};
use crate::disk;

/// One failed turn, as the transcript's API error line records it
/// (`turn.failed`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Turn {
    pub(crate) event_id: i64,
    #[serde(default)]
    pub(crate) at_ms: i64,
    #[serde(default)]
    pub(crate) status: Option<i64>,
    /// The engine's `error` tag: `overloaded`, `rate_limit`, ... (`kind` in
    /// the facts, `error_kind` in the event).
    #[serde(default, rename = "kind")]
    pub(crate) error_kind: Option<String>,
    /// The text the engine showed.
    #[serde(default, rename = "text")]
    pub(crate) text: String,
}

impl Turn {
    /// The model cause this line names, if any: Claude Code writes the API
    /// error line and waits at its prompt, so a failed turn is an
    /// interruption of the execution, never its end.
    ///
    /// The engine's own tags (`status`, `error`) decide when it wrote them;
    /// an engine that wrote neither (Claude Code before 2.1) is read from
    /// its text. The order is the contract's: an expired login, then a
    /// model that is not answering, then an exhausted context.
    pub(crate) fn cause(&self) -> Option<Cause> {
        let text = self.text.to_lowercase();
        let kind = self.error_kind.as_deref().unwrap_or_default();
        if matches!(self.status, Some(401 | 403))
            || kind == "authentication_failed"
            || text.contains("/login")
        {
            return Some(Cause::ModelAuth);
        }
        // `Prompt is too long`: the context window is spent, and no retry
        // of the same native session can help.
        if text.contains("prompt is too long") {
            return Some(Cause::ContextExhausted);
        }
        if matches!(self.status, Some(529 | 503 | 500 | 429))
            || matches!(kind, "overloaded" | "rate_limit" | "server_error")
            // A connection error has no status (`Connection lost
            // mid-response`, `API Error: Connection error`).
            || self.status.is_none()
        {
            return Some(Cause::ModelUnavailable);
        }
        None
    }

    /// Whether the model refused the request in a way no retry changes:
    /// neither transient, nor a login, nor an exhausted context (a 400 of
    /// another kind, a 404, a 413). The engine may wait at its prompt after
    /// it (no interruption: the agent can go on another way); an engine that
    /// ended after it, with no progress since, is a `model_error` end.
    pub(crate) fn model_error(&self) -> bool {
        self.cause().is_none()
    }

    /// The evidence of an interruption told from this turn: its event,
    /// status, error tag and text.
    pub(crate) fn evidence(&self) -> Map<String, Value> {
        let mut evidence = Map::new();
        evidence.insert("event_id".to_string(), json!(self.event_id));
        evidence.insert(
            "status".to_string(),
            self.status.map_or(Value::Null, |status| json!(status)),
        );
        evidence.insert(
            "error".to_string(),
            self.error_kind.clone().map_or(Value::Null, Value::String),
        );
        evidence.insert(
            "text".to_string(),
            json!(crate::deliver::one_line(&self.text, 600)),
        );
        evidence
    }
}

/// A tool call that failed, with the engine's error text (`tool.failed`).
/// A full disk ends a turn with one — Claude Code's ENOSPC message — and
/// leaves the engine at its prompt; no other record of the execution says
/// so, so the recovery reads it here.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ToolFailure {
    pub(crate) event_id: i64,
    #[serde(default)]
    pub(crate) at_ms: i64,
    /// The engine's error text, as the transcript showed it.
    #[serde(default)]
    pub(crate) text: String,
}

impl ToolFailure {
    /// The cause this failure names, if any: a full disk is the one tool
    /// failure that interrupts an execution (any other failed tool is the
    /// work's, and the engine goes on).
    pub(crate) fn cause(&self) -> Option<Cause> {
        let text = self.text.to_lowercase();
        (text.contains("enospc") || text.contains("disk is full") || text.contains("no space left"))
            .then_some(Cause::DiskFull)
    }
}

/// Cause read from a persisted `execution.ended` event: the Bridge's three
/// current [`EndCause`] variants plus the historical `memory_limit` variant
/// emitted on 2026-11-08 (`4492e363..47717497`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedEndCause {
    Exited,
    Stopped,
    Lost,
    MemoryLimit,
}

impl From<EndCause> for RecordedEndCause {
    fn from(cause: EndCause) -> Self {
        match cause {
            EndCause::Exited => Self::Exited,
            EndCause::Stopped => Self::Stopped,
            EndCause::Lost => Self::Lost,
        }
    }
}

/// The engine's end, as `execution.ended` recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct End {
    pub(crate) event_id: i64,
    pub(crate) ended_at_ms: i64,
    /// `exited`, `stopped` or `lost` (the Bridge's three), plus legacy
    /// `memory_limit` written on 2026-11-08.
    pub(crate) cause: RecordedEndCause,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) evidence: Option<String>,
}

/// Lifecycle state of an execution from `RECOVERY_FACTS`: either live
/// (`ended_at_ms` and all `execution.ended` fields absent) or ended with
/// its full `execution.ended` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExecutionState {
    Running,
    Ended(End),
}

/// The stop-like command action returned by `RECOVERY_FACTS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopAction {
    Stop,
    Discard,
}

/// A Stop or Discard into the session during the execution.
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
    /// The recovery's own: a handoff's Stop, or a retry's. It is part of a
    /// revival, never an interruption of its own.
    pub(crate) fn ours(&self) -> bool {
        self.key.starts_with(KEY_PREFIX)
    }

    /// Whether the dispatcher sent it to stop a cancelled task's turn
    /// (`cancel-stop-<task>-<execution>`, GitHub #76). It interrupts a turn
    /// so the notice can be typed; it does not end the session, so the
    /// recovery must not record it as `final`.
    pub(crate) fn cancelled_task(&self) -> bool {
        self.principal == crate::dispatch::DISPATCHER && self.key.starts_with("cancel-stop-")
    }

    /// Whether it may have stopped the engine: one refused before typing
    /// stopped nothing.
    pub(crate) fn reached(&self) -> bool {
        self.succeeded != Some(false)
            || self
                .error
                .as_deref()
                .is_some_and(|error| error.contains(spawn_core::bridge::MAY_HAVE_TYPED))
    }
}

/// The facts a cause is told from, gathered for one fact (a turn, an end or
/// an outage) by the loop. Everything but the host's own observations (the
/// terminal server, the disk, the credentials) is recorded.
#[derive(Debug, Clone, Default)]
pub(crate) struct Facts<'a> {
    /// The end of the execution, when it ended.
    pub(crate) end: Option<&'a End>,
    /// A Stop or Discard from a person, the supervisor, a cancelled task, or
    /// the dispatcher's restart/reassign (never the recovery's own),
    /// paired with its attribution.
    pub(crate) stop: Option<StopFact<'a>>,
    /// The integrator's over-budget record of the task
    /// (`{"event_id", "record": {"budget", ...}}`).
    pub(crate) over_budget: Option<&'a Value>,
    /// The execution's resource envelope killed it (objective 029's facts).
    pub(crate) memory: Option<&'a Value>,
    /// The terminal server that ran the execution is gone ([`server_gone`](super::classify::server_gone)):
    /// a host restart took the execution with it.
    pub(crate) terminal_server_gone: bool,
    /// A free-space reading of the workspace's filesystem under the floor,
    /// taken at the end.
    pub(crate) disk: Option<&'a disk::Reading>,
    /// The database outage the execution lived through.
    pub(crate) outage: Option<&'a Outage>,
    /// The failed turn the engine ended after, with no progress since, when
    /// the model refused it for good ([`Turn::model_error`]).
    pub(crate) model_error: Option<&'a Turn>,
    /// Whether the session is a retired resident: how a `stopped` end came
    /// about, in its evidence.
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

/// How the dispatcher attributed the reaching external Stop that ended an
/// execution, when the dispatcher sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopKind {
    /// A person's, the supervisor's, or an unattributed Stop/Discard.
    Other,
    /// The dispatcher's cancel-stop (`cancel-stop-<task>-<execution>`).
    CancelledTask,
    /// `restart-<task>-<n>-stop`, of the task's latest `task.restarted`
    /// (`n`).
    Restarted { task: i64, n: i64 },
    /// `reassign-<task>-stop`, of the task whose `task.cancelled` names
    /// `reassigned_as` (`to_task`), whose worker runs in `to_session`.
    Reassigned {
        task: i64,
        to_task: i64,
        to_session: Option<String>,
    },
}

/// The reaching external Stop (never the recovery's own) paired with its
/// dispatcher attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopFact<'a> {
    pub(crate) stop: &'a Stop,
    pub(crate) kind: StopKind,
}

/// A database outage the loop lived through: its first failed pass, the
/// first good one, and how many passes failed in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outage {
    pub(crate) from_ms: i64,
    pub(crate) to_ms: i64,
    pub(crate) failed_passes: u32,
    pub(crate) error: String,
}

impl Outage {
    /// The evidence of the wait this outage opens: its window, its passes,
    /// one line of the error.
    pub(crate) fn evidence(&self) -> Map<String, Value> {
        let mut evidence = Map::new();
        evidence.insert("from_ms".to_string(), json!(self.from_ms));
        evidence.insert("to_ms".to_string(), json!(self.to_ms));
        evidence.insert("failed_passes".to_string(), json!(self.failed_passes));
        evidence.insert(
            "error".to_string(),
            json!(crate::deliver::one_line(&self.error, 300)),
        );
        evidence
    }
}
