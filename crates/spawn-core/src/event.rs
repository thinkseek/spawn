//! Unified event vocabulary and stored event records.

use serde::{Deserialize, Serialize};

use crate::id::{AgentId, BranchName, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::observation::Observation;
use crate::screen::ScreenState;
use crate::time::Timestamp;

pub(crate) const ARCHIVE_REASON_MAX: usize = 500;

/// Wire name of Claude Code, interactive in a terminal: the engine every
pub const ENGINE: &str = "claude";

/// System that produced a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The engine's transcript (Claude Code's, read through its driver,
    Claude,
    /// Agent Bridge lifecycle facts.
    Bridge,
    /// Observer judgements (`observation.recorded`, which restore Observer state)
    Observer,
    /// SQL gateway command intake and completion.
    Gateway,
    /// The control stream: missions, tasks, residents and landings
    Control,
    /// The `model.usage` of a remote agent's model calls, which the ledger
    Usage,
}

impl_str_enum!(Source, parse {
    Claude => "claude",
    Bridge => "bridge",
    Observer => "observer",
    Gateway => "gateway",
    Control => "control",
    Usage => "usage",
});

/// Which models a Claude Code engine runs on (docs/fleet-architecture.md,
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProfile {
    /// The main model of Claude Code's own settings; the small model (the
    #[default]
    Default,
    /// Every model through the model relay, on the cheap provider: for
    Cheap,
}

impl_str_enum!(ModelProfile, parse {
    Default => "default",
    Cheap => "cheap",
});

impl ModelProfile {
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_default(&self) -> bool {
        *self == Self::Default
    }
}

/// A step of a command's handling the Bridge records, so that a retried
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStep {
    /// The start mounted its workspace (`workspace` on the record). A mount
    Mounted,
    /// That mount went again before an execution used it.
    MountReleased,
    /// The Bridge is about to type the command's prompt or input.
    Typing,
    /// The typing succeeded.
    Typed,
    /// An input that waits for its turn: the pane did not take text when
    Waiting,
    /// The Bridge is about to press a key command's key
    Pressing,
    /// The key was sent to the pane.
    Pressed,
    /// A guarded key press aborted cleanly before touching the pane (for
    PressAborted,
}

/// Why a checkpoint commit was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointReason {
    /// A tool call finished.
    ToolCompleted,
    /// The model finished a turn.
    TurnStopped,
    /// The execution ended.
    ExecutionEnded,
    /// `main` was merged into the agent's branch: cleanly when an execution
    BaseMerged,
    /// The work of a cancelled task was set aside: a commit on top of the
    SetAside,
    /// An agent's work a node returned (AR-5C): the commits of a remote
    NodeReturned,
}

/// How an execution ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndCause {
    /// The engine process exited by itself.
    Exited,
    /// A stop command terminated the execution.
    Stopped,
    /// No runner the Bridge started runs the execution any more, and none
    Lost,
}

/// One workspace commit linked to the event that records why it happened.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactRef {
    /// Store name.
    pub project: String,
    /// Branch that received the commit.
    pub branch: BranchName,
    /// Commit identifier.
    pub commit: CommitId,
}

/// Where an agent's branch started, recorded by the start that created it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Fork {
    /// What it was created from: `main`, or the start's `from` (another
    pub from: String,
    /// The commit the branch was created at.
    pub commit: CommitId,
}

/// What an engine was launched with, as far as it is no secret (issue #79).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LaunchSummary {
    /// The model relay the inline settings point the engine at
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// The main model the inline settings pin; unset for Claude Code's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The small, fast model (the haiku slot) the inline settings pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_model: Option<String>,
    /// The Claude Code configuration directory the engine runs with
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
}

impl LaunchSummary {
    /// Whether it says nothing: an engine on Claude Code's own settings in
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `url`'s scheme, host and port, with no path, query or fragment.
    pub fn relay_origin(url: &str) -> Option<String> {
        let (scheme, rest) = url.split_once("://")?;
        if rest.contains('@') {
            return None;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let scheme_ok = !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
        let (host, port) = if let Some(inside) = authority.strip_prefix('[') {
            let (address, after) = inside.split_once(']')?;
            let address_ok = !address.is_empty()
                && address
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
            if !address_ok {
                return None;
            }
            (&authority[..address.len() + 2], after)
        } else {
            let end = authority.find(':').unwrap_or(authority.len());
            let host = &authority[..end];
            let host_ok = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
            if !host_ok {
                return None;
            }
            (host, &authority[end..])
        };
        let port_ok = port.is_empty()
            || port.strip_prefix(':').is_some_and(|digits| {
                !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
            });
        (scheme_ok && port_ok).then(|| format!("{scheme}://{host}{port}"))
    }
}

/// What runs as a background job of the engine: work the agent started
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobKind {
    /// A shell command in the background: a Bash call with
    Bash,
    /// A Monitor: a command whose output lines the engine delivers as
    Monitor,
    /// An Agent launched in the background (`isAsync`). It can run again
    Agent,
}

impl_str_enum!(BackgroundJobKind, as_str {
    Bash => "bash",
    Monitor => "monitor",
    Agent => "agent",
});

/// How a background job ended, as the engine reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobEnd {
    /// It finished (exit status 0, or a Monitor's command ended).
    Completed,
    /// It finished with a failing status.
    Failed,
    /// The engine killed it (low memory, a stop from its UI).
    Killed,
    /// The agent stopped it (`TaskStop`, which succeeded), or the engine
    Stopped,
    /// A Monitor that ran out its time.
    Expired,
    /// An end the engine named in a way this build does not know.
    #[serde(other)]
    Ended,
}

impl_str_enum!(JobEnd, as_str {
    Completed => "completed",
    Failed => "failed",
    Killed => "killed",
    Stopped => "stopped",
    Expired => "expired",
    Ended => "ended",
});

impl JobEnd {
    pub(crate) fn from_status(status: &str) -> Self {
        match status.trim() {
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "killed" => Self::Killed,
            "stopped" => Self::Stopped,
            "expired" => Self::Expired,
            _ => Self::Ended,
        }
    }
}

macro_rules! define_event_kind {
    (
        $(#[doc = $edoc:literal])*
        pub enum EventKind {
            $(
                $(#[doc = $vdoc:literal])*
                #[serde(rename = $wire:literal)]
                $variant:ident {
                    $(
                        $(#[doc = $fdoc:literal])*
                        $(#[serde($($fserde:tt)*)])?
                        $field:ident : $fty:ty
                    ),* $(,)?
                }
            ),* $(,)?
        }
    ) => {
        $(#[doc = $edoc])*
        #[derive(Debug, Clone, PartialEq)]
        pub enum EventKind {
            $(
                $(#[doc = $vdoc])*
                $variant { $($(#[doc = $fdoc])* $field : $fty),* }
            ),*
        }

        /// Every active dotted wire name emitted by [`EventKind::name`].
        pub const ACTIVE_EVENT_NAMES: &[&str] = &[$($wire),*];

        impl EventKind {
            /// Compile-time exhaustive mapping from every [`EventKind`] variant to its wire name.
            pub const fn wire_name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $wire,)*
                }
            }
        }

        #[derive(Serialize)]
        #[serde(tag = "name", content = "detail")]
        enum EventKindSer<'a> {
            $(
                #[serde(rename = $wire)]
                $variant { $($(#[serde($($fserde)*)])? $field : &'a $fty),* }
            ),*
        }

        impl<'a> From<&'a EventKind> for EventKindSer<'a> {
            fn from(kind: &'a EventKind) -> Self {
                match kind {
                    $(EventKind::$variant { $($field),* } => Self::$variant { $($field),* },)*
                }
            }
        }

        #[derive(Deserialize)]
        #[serde(tag = "name", content = "detail")]
        enum EventKindDe {
            $(
                #[serde(rename = $wire)]
                $variant { $($(#[serde($($fserde)*)])? $field : $fty),* }
            ),*
        }

        impl From<EventKindDe> for EventKind {
            fn from(kind: EventKindDe) -> Self {
                match kind {
                    $(EventKindDe::$variant { $($field),* } => Self::$variant { $($field),* },)*
                }
            }
        }
    };
}

define_event_kind! {
/// Source-independent event vocabulary. Wire names are stable.
pub enum EventKind {
    /// A native engine session started or resumed. The Bridge records a
    #[serde(rename = "session.native_started")]
    NativeSessionStarted {
        /// Engine that owns the native session: [`ENGINE`].
        engine: String,
        /// Native session identifier, used for resume.
        native_session_id: String,
        /// Transcript path when the engine reports one.
        transcript_path: Option<String>,
        /// The engine's version, as its transcript names it (Claude Code's
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_version: Option<String>,
    },
    /// The engine compacted the native session's context (Claude Code's
    #[serde(rename = "session.compacted")]
    SessionCompacted {
        /// What started it (`auto` or `manual`), when the line says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
        /// The context's tokens before it, when the line says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pre_tokens: Option<u64>,
    },
    /// The session became a child of another session.
    #[serde(rename = "session.linked")]
    SessionLinked {
        /// Parent session.
        parent_session_id: SessionId,
    },
    /// A prompt reached the engine.
    #[serde(rename = "message.received")]
    MessageReceived {},
    /// The Bridge typed a command's text with its marker
    #[serde(rename = "message.typed")]
    MessageTyped {
        /// The command whose text carried the marker.
        command_id: CommandId,
    },
    /// A transcript's user line (a prompt, not a tool result) held the
    #[serde(rename = "message.taken")]
    MessageTaken {
        /// The command the marker names.
        command_id: CommandId,
    },
    /// The agent answered a message by its id (spawn ack <id>
    #[serde(rename = "message.acted")]
    MessageActed {
        /// The command whose message was answered.
        command_id: CommandId,
        /// `done` or `declined`.
        outcome: String,
        /// Why, required for `declined`; none for a plain `done`.
        why: Option<String>,
    },
    /// A tool call started.
    #[serde(rename = "tool.started")]
    ToolStarted {
        /// Engine tool name.
        tool_name: String,
        /// Engine tool call identifier.
        tool_use_id: String,
        /// The call's key input in a few words, for a person reading the
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// The summary is the call's whole input, unredacted and uncut (a
        #[serde(default, skip_serializing_if = "is_false")]
        summary_whole: bool,
    },
    /// A tool call succeeded.
    #[serde(rename = "tool.completed")]
    ToolCompleted {
        /// Engine tool call identifier.
        tool_use_id: String,
        /// Reported duration.
        duration_ms: Option<u64>,
        /// Bounded, redacted preview of the tool's output when collected by the
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_preview: Option<String>,
    },
    /// A tool call failed.
    #[serde(rename = "tool.failed")]
    ToolFailed {
        /// Engine tool call identifier.
        tool_use_id: String,
        /// Engine error text, truncated.
        error: String,
    },
    /// The model finished one turn. This is not task completion.
    #[serde(rename = "turn.stopped")]
    TurnStopped {
        /// Input tokens when reported.
        input_tokens: Option<u64>,
        /// Output tokens when reported.
        output_tokens: Option<u64>,
    },
    /// One model call's usage, read from an assistant line of the
    #[serde(rename = "model.usage")]
    ModelUsage {
        /// The engine's `message.id`.
        message_id: String,
        /// The engine's `message.model`.
        model: String,
        /// The line's own time (`timestamp`), epoch milliseconds.
        at_ms: i64,
        /// `input_tokens`.
        input_tokens: u64,
        /// `output_tokens`.
        output_tokens: u64,
        /// `cache_creation_input_tokens`.
        cache_write_tokens: u64,
        /// `cache_read_input_tokens`.
        cache_read_tokens: u64,
    },
    /// The turn ended with an engine or API failure.
    #[serde(rename = "turn.failed")]
    TurnFailed {
        /// The error text the engine showed, truncated (the line's
        error: String,
        /// The engine's `apiErrorStatus`: the HTTP status of the failed
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<i64>,
        /// The engine's `error` tag: `overloaded`, `rate_limit`,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
    },
    /// The agent started a background job ([`BackgroundJobKind`]), read from its
    #[serde(rename = "job.started")]
    JobStarted {
        /// The engine's task id (`b8w03og7k`, an Agent's `a5e451ae390ad7923`).
        job_id: String,
        /// Bash, Monitor or Agent.
        kind: BackgroundJobKind,
    },
    /// A background job ended, read from the transcript: the engine's
    #[serde(rename = "job.ended")]
    JobEnded {
        /// The engine's task id.
        job_id: String,
        /// How it ended.
        how: JobEnd,
    },
    /// An execution started in a terminal against a workspace. The
    #[serde(rename = "execution.started")]
    ExecutionStarted {
        /// Engine of the execution: [`ENGINE`].
        engine: String,
        /// Mounted workspace.
        workspace: WorkspaceId,
        /// Command that created the execution.
        command_id: CommandId,
        /// Set when this start created the agent's branch: where it began.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork: Option<Fork>,
        /// Models the engine runs on; left out for the default profile.
        #[serde(default, skip_serializing_if = "ModelProfile::is_default")]
        model: ModelProfile,
        /// The length of the engine's transcript when the execution started
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript_from: Option<u64>,
        /// What the engine was launched with, no secret in it
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<LaunchSummary>,
    },
    /// The execution's terminal started, on this terminal server: the
    #[serde(rename = "execution.terminal_started")]
    TerminalStarted {
        /// The terminal server.
        server: crate::port::TerminalServer,
    },
    /// The execution ended.
    #[serde(rename = "execution.ended")]
    ExecutionEnded {
        /// How it ended.
        cause: EndCause,
        /// Process exit code when the OS reported one.
        exit_code: Option<i32>,
        /// The signal that killed the engine, when one did (`9` for a
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// What the Bridge saw when it ended an execution no runner of its
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
    },
    /// An ending execution's final checkpoint committed and its terminal is
    #[serde(rename = "execution.unmounting")]
    ExecutionUnmounting {},
    /// A step of a command's handling ([`CommandStep`]), keyed
    #[serde(rename = "command.step")]
    CommandStepped {
        /// The command.
        command_id: CommandId,
        /// The step.
        step: CommandStep,
        /// For [`CommandStep::Mounted`] and [`CommandStep::MountReleased`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceId>,
    },
    /// The end of an execution kept failing: its final checkpoint, or its
    #[serde(rename = "execution.end_stalled")]
    ExecutionEndStalled {
        /// How the execution was ending.
        cause: EndCause,
        /// Process exit code when the OS reported one.
        exit_code: Option<i32>,
        /// End attempts that failed so far (final checkpoints, or kills the
        failures: u32,
        /// The last failure.
        error: String,
    },
    /// The workspace store persisted a checkpoint.
    #[serde(rename = "artifact.committed")]
    ArtifactCommitted {
        /// Trigger of the checkpoint.
        reason: CheckpointReason,
        /// Commit reference.
        artifact: ArtifactRef,
        /// For a merge of main (`base_merged`): the files it changed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    /// A checkpoint found the agent's branch gone from its store while its
    #[serde(rename = "artifact.branch_recreated")]
    ArtifactBranchRecreated {
        /// The made-again commit.
        artifact: ArtifactRef,
        /// What it was made on, if anything.
        parent: Option<CommitId>,
    },
    /// One transcript's pass to the transcript archive copied nothing
    #[serde(rename = "archive.failed")]
    ArchiveFailed {
        /// The engine's native session id: which transcript.
        native: String,
        /// Why the pass copied nothing.
        reason: String,
    },
    /// The first pass that copied a transcript after an `archive.failed` of
    #[serde(rename = "archive.resumed")]
    ArchiveResumed {
        /// The engine's native session id: which transcript.
        native: String,
        /// How far that pass moved the transcript's archived offset.
        copied: u64,
    },
    /// Merging the source's `main` into an agent's branch conflicted: the
    #[serde(rename = "merge.conflicted")]
    MergeConflicted {
        /// Conflicting paths.
        files: Vec<String>,
        /// The agent's mounted workspace holds the merge with conflict
        marked: bool,
    },
    /// The SQL gateway accepted a command.
    #[serde(rename = "command.accepted")]
    CommandAccepted {
        /// Accepted command.
        command_id: CommandId,
    },
    /// A worker finished a command.
    #[serde(rename = "command.finished")]
    CommandFinished {
        /// Finished command.
        command_id: CommandId,
        /// Whether the command succeeded.
        succeeded: bool,
        /// Failure text when it did not.
        error: Option<String>,
    },
    /// The Bridge read the tail of a Claude pane.
    #[serde(rename = "screen.observed")]
    ScreenObserved {
        /// Detected pane state.
        state: ScreenState,
        /// Line that decided the state.
        evidence: String,
    },
    /// The Observer recorded a semantic judgement.
    #[serde(rename = "observation.recorded")]
    ObservationRecorded {
        /// Judgement.
        observation: Observation,
    },
    /// One record of the control stream: a mission, task, resident or
    #[serde(rename = "control.recorded")]
    ControlRecorded {
        /// The record, `{"type": ..., ...}`.
        record: serde_json::Value,
    },
    /// One fact of a node (multi-host): its join, drain, undrain, removal,
    #[serde(rename = "node.recorded")]
    NodeRecorded {
        /// The record, `{"type": "node.<fact>", "name": ..., ...}`.
        record: serde_json::Value,
    },
    /// One change to the grading catalog (docs/agent-grading.md): a
    #[serde(rename = "grading.recorded")]
    GradingRecorded {
        /// The record, `{"type": "preset.…", ...}`.
        record: serde_json::Value,
    },
    /// Global agent runtime event fused from PTY, native-session, and control sources
    #[serde(rename = "agent.observed")]
    AgentObserved {
        /// Target Herdr terminal address (`t1` or `machine/t1`).
        terminal_address: String,
        /// Correlated verified Spawn worker session id when present, as metadata only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        managed_session_id: Option<String>,
        /// Detected agent engine (`claude`, `codex`, `agy`, ...), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        /// Native session identifier associated with the event, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        /// Provenance fidelity (`screen_only`, `control_only`, `session_enriched`).
        fidelity: String,
        /// Contributing event origins (`herdr_pty`, `native_session`, `spawn_control`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        origins: Vec<String>,
        /// Normalized fused event kind wire tag (`tool_started`, `assistant_message`, ...).
        event_kind: String,
        /// Bounded, secret-redacted human-readable event summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Producer UTC timestamp in milliseconds when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_at_ms: Option<i64>,
        /// Bounded, secret-redacted structured metadata payload (no raw terminal dumps).
        #[serde(default)]
        metadata: serde_json::Value,
    },
    /// Lifecycle transition of a persistent global agent queue item (`Wave-AR AR-4C`).
    #[serde(rename = "agent.queue_updated")]
    AgentQueueUpdated {
        /// Target Herdr terminal address (`t1` or `machine/t1`).
        terminal_address: String,
        /// Correlated verified Spawn worker session id when present, as metadata only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        managed_session_id: Option<String>,
        /// Row identifier in `spawn_agent_queue`.
        queue_id: i64,
        /// Transition verb (`queued`, `delivering`, `requeued`, `edited`, `reordered`, `promoted`, `delivered`, `cancelled`, `failed`, `steered`, `interrupted`, `lease_expired`).
        action: String,
        /// Delivery mode (`auto`, `steer`, `queue`, `interrupt`).
        mode: String,
        /// Resulting queue item status (`queued`, `delivering`, `delivered`, `cancelled`, `failed`).
        status: String,
        /// Acting principal (`human`, `owner`, ...).
        principal: String,
        /// Bounded, secret-redacted preview of the queued message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Redacted delivery failure detail when `status` is `failed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes &bool"
)]
const fn is_false(b: &bool) -> bool {
    !*b
}

impl Serialize for EventKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::MessageReceived {} | Self::ExecutionUnmounting {} => {
                use serde::ser::SerializeMap as _;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("name", self.wire_name())?;
                map.end()
            }
            other => EventKindSer::from(other).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for EventKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Some(obj) = value.as_object()
            && matches!(obj.get("detail"), None | Some(serde_json::Value::Null))
            && let Some(name) = obj.get("name").and_then(serde_json::Value::as_str)
        {
            match name {
                "message.received" => return Ok(Self::MessageReceived {}),
                "execution.unmounting" => return Ok(Self::ExecutionUnmounting {}),
                _ => {}
            }
        }
        EventKindDe::deserialize(value)
            .map(Self::from)
            .map_err(serde::de::Error::custom)
    }
}

impl EventKind {
    /// Stable dotted wire name.
    pub const fn name(&self) -> &'static str {
        self.wire_name()
    }

    /// Whether `name` is one of the active [`EventKind`] wire names in this build,
    pub fn is_known_name(name: &str) -> bool {
        if ACTIVE_EVENT_NAMES.contains(&name) {
            return true;
        }
        match serde_json::from_value::<Self>(serde_json::json!({ "name": name })) {
            Ok(_) => true,
            Err(err) => !err
                .to_string()
                .starts_with(&format!("unknown variant `{name}`, ")),
        }
    }

    /// Whether this is a control-session record (a control-stream, node,
    pub fn is_control(&self) -> bool {
        matches!(
            self,
            Self::ControlRecorded { .. } | Self::NodeRecorded { .. } | Self::GradingRecorded { .. }
        )
    }

    pub(crate) fn checkpoint_reason(&self) -> Option<CheckpointReason> {
        match self {
            Self::ToolCompleted { .. } | Self::ToolFailed { .. } => {
                Some(CheckpointReason::ToolCompleted)
            }
            Self::TurnStopped { .. } | Self::TurnFailed { .. } => {
                Some(CheckpointReason::TurnStopped)
            }
            _ => None,
        }
    }
}

/// Per-session sequence, starting at one.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct SessionSeq(pub u64);

/// Store-wide position, used by global readers and CDC cursors.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct GlobalPosition(pub u64);

/// Event content before the store assigns order and time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEvent {
    /// Owning agent.
    pub agent_id: AgentId,
    /// Owning logical session.
    pub session_id: SessionId,
    /// Owning execution for execution-scoped facts.
    pub execution_id: Option<ExecutionId>,
    /// Producer.
    pub source: Source,
    /// Producer key. A repeated `(session, source, key)` is stored once.
    pub source_event_id: Option<String>,
    /// Event content.
    pub kind: EventKind,
}

/// Stored, immutable event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// Store-wide position. The textual event id is `evt_<position>`.
    pub position: GlobalPosition,
    /// Per-session sequence.
    pub session_seq: SessionSeq,
    /// Store-assigned record time.
    pub recorded_at: Timestamp,
    /// Event content.
    #[serde(flatten)]
    pub event: NewEvent,
}

/// Result of an append.
#[derive(Debug, Clone, PartialEq)]
pub struct Appended {
    /// Stored record: the new one, or the existing one for a repeated key.
    pub record: EventRecord,
    /// False when the source key already existed.
    pub inserted: bool,
}
