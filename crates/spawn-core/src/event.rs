//! Unified event vocabulary and stored event records.
//!
//! Every producer (the engine's transcript, Bridge, Observer, SQL gateway)
//! writes the same [`EventKind`] values. The store assigns the
//! per-session sequence, the global position and the record time; producer
//! clocks never decide order.

use serde::{Deserialize, Serialize};

use crate::id::{AgentId, BranchName, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::observation::Observation;
use crate::screen::ScreenState;
use crate::time::Timestamp;

/// The longest `archive.failed` reason, in characters: a longer one is cut
/// on a character boundary (objective 179).
pub(crate) const ARCHIVE_REASON_MAX: usize = 500;

/// Wire name of Claude Code, interactive in a terminal: the engine every
/// execution runs, and the default driver (`crate::driver::DEFAULT`, the
/// only one registered). Executions and native sessions record it in their
/// `engine` field, which the `agent_executions` view shows; the Bridge
/// resolves a driver from it (`crate::driver::driver_or_default`), so a
/// record naming another engine still reads, as Claude Code's.
pub const ENGINE: &str = "claude";

/// System that produced a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The engine's transcript (Claude Code's, read through its driver,
    /// `crate::driver`), and the runner's exit report. The wire name stays
    /// `claude`.
    Claude,
    /// Agent Bridge lifecycle facts.
    Bridge,
    /// Observer judgements (`observation.recorded`, which restore Observer state)
    /// and read-only external agent telemetry (`agent.observed`, persisted into
    /// isolated terminal ledger sessions and ignored by Observer classification).
    Observer,
    /// SQL gateway command intake and completion.
    Gateway,
    /// The control stream: missions, tasks, residents and landings
    /// (docs/fleet-architecture.md §10.1).
    Control,
    /// The `model.usage` of a remote agent's model calls, which the ledger
    /// derives from a node's `agent.observed` entries and keys as the
    /// entry: a source of its own, so an observation's key never shadows
    /// a usage record's, nor the reverse (AR-5C).
    Usage,
}

impl Source {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Bridge => "bridge",
            Self::Observer => "observer",
            Self::Gateway => "gateway",
            Self::Control => "control",
            Self::Usage => "usage",
        }
    }

    /// Parse a wire name.
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Claude,
            Self::Bridge,
            Self::Observer,
            Self::Gateway,
            Self::Control,
            Self::Usage,
        ]
        .into_iter()
        .find(|source| source.as_str() == text)
    }
}

/// Which models a Claude Code engine runs on (docs/fleet-architecture.md,
/// "Engine models"). A session keeps the profile it last started with
/// until a start or resume names another.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProfile {
    /// The main model of Claude Code's own settings; the small model (the
    /// haiku slot, for background work) through the model relay.
    #[default]
    Default,
    /// Every model through the model relay, on the cheap provider: for
    /// simple, well-specified work.
    Cheap,
}

impl ModelProfile {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Cheap => "cheap",
        }
    }

    /// Parse a wire name.
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Default, Self::Cheap]
            .into_iter()
            .find(|profile| profile.as_str() == text)
    }

    /// The default profile, which a record leaves out.
    #[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes a reference
    fn is_default(&self) -> bool {
        *self == Self::Default
    }
}

/// A step of a command's handling the Bridge records, so that a retried
/// command (its lease expired, its tick failed) or a restarted Bridge knows
/// which irreversible effects already happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStep {
    /// The start mounted its workspace (`workspace` on the record). A mount
    /// with no `execution.started` of the command and no
    /// [`CommandStep::MountReleased`] is unmounted when the Bridge recovers.
    Mounted,
    /// That mount went again before an execution used it.
    MountReleased,
    /// The Bridge is about to type the command's prompt or input.
    Typing,
    /// The typing succeeded.
    Typed,
    /// An input that waits for its turn: the pane did not take text when
    /// the Bridge read it (a turn runs, a dialog shows, the capture keeps
    /// failing), or an earlier input of the session still waits, or the
    /// session's last typed input has not been answered yet. Nothing was
    /// typed and the command stays unfinished; the Bridge types it once the
    /// pane reads ready, or fails it when the session's execution ends
    /// first. Only an input from outside Spawn's own loops waits
    /// (`crate::bridge::waits`). Recorded once per command.
    Waiting,
    /// The Bridge is about to press a key command's key
    /// ([`crate::command::CommandAction::Key`]). A key's own steps, never
    /// `typing`/`typed`: those say an input was typed and waits for its
    /// answer (a turn), and an Esc starts no turn.
    Pressing,
    /// The key was sent to the pane.
    Pressed,
    /// A guarded key press aborted cleanly before touching the pane (for
    /// example, optimistic dialog CAS failed or selection fidelity was missing),
    /// consuming one retry slot across Bridge restarts without sending a key.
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
    /// starts or resumes, or into its mounted workspace between turns (a
    /// `conflict` verdict, a task's delivery).
    BaseMerged,
    /// The work of a cancelled task was set aside: a commit on top of the
    /// branch whose tree is the checkpoint the task started from, written by
    /// the dispatcher while nothing of the agent ran
    /// ([`crate::port::WorkspaceStore::set_aside`]). The work stays in its
    /// parent.
    SetAside,
    /// An agent's work a node returned (AR-5C): the commits of a remote
    /// agent job's bundle, fetched by the integrator and pushed without
    /// force to the agent's branch, recorded under the job's execution
    /// (key `node-return:<job>:<epoch>`, so it is recorded once).
    NodeReturned,
}

/// How an execution ended.
///
/// Closed `snake_case` wire enum: `"exited"`, `"stopped"`, `"lost"`. Any other
/// wire string is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndCause {
    /// The engine process exited by itself.
    Exited,
    /// A stop command terminated the execution.
    Stopped,
    /// No runner the Bridge started runs the execution any more, and none
    /// left an exit status: its terminal disappeared, or is there and hosts
    /// no runner (a dead pane, a shell restored after a restart). The end
    /// record's `evidence` says which.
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
    /// agent's id, meaning its branch head, or a full commit id). Records
    /// from before the cross-host cut may say `spawn/<agent>` (adopted from
    /// another host's push).
    pub from: String,
    /// The commit the branch was created at.
    pub commit: CommitId,
}

/// What an engine was launched with, as far as it is no secret (issue #79):
/// recorded on [`EventKind::ExecutionStarted`] so `spawn fleet` and
/// `/api/fleet` show where an engine's models come from. Names and an
/// address, never a key: the relay's address is its scheme, host and port
/// only ([`LaunchSummary::relay_origin`]), whatever the configured URL held.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LaunchSummary {
    /// The model relay the inline settings point the engine at
    /// (`ANTHROPIC_BASE_URL`): scheme, host and port. Unset when the engine
    /// runs on Claude Code's own settings: no relay configured, or a
    /// default-profile start whose relay was unreachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// The main model the inline settings pin; unset for Claude Code's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The small, fast model (the haiku slot) the inline settings pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_model: Option<String>,
    /// The Claude Code configuration directory the engine runs with
    /// (`CLAUDE_CONFIG_DIR`, from `SPAWN_CLAUDE_CONFIG_DIR`); unset for the
    /// user's own `~/.claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
}

impl LaunchSummary {
    /// Whether it says nothing: an engine on Claude Code's own settings in
    /// the user's own directory, which a record leaves out.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `url`'s scheme, host and port, with no path, query or fragment.
    /// `None` for text with no `scheme://host`, for a URL that holds a user
    /// or a password anywhere (an `@`: nothing of it is shown, however the
    /// rest would parse), and for an authority that is not a host and an
    /// optional all-digit port (a second `:` outside IPv6 brackets, an
    /// empty or non-digit port).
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
/// that goes on after its turn ends, and whose end the engine reports to
/// the agent by waking it (docs/fleet-architecture.md §2, "Waiting on its
/// own job").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobKind {
    /// A shell command in the background: a Bash call with
    /// `run_in_background`, or one the engine moved there (its timeout ran
    /// out, or a message had to reach the agent).
    Bash,
    /// A Monitor: a command whose output lines the engine delivers as
    /// events. It expires by itself (within an hour).
    Monitor,
    /// An Agent launched in the background (`isAsync`). It can run again
    /// under the same id when a message resumes it; each run is a start
    /// and an end of the job.
    Agent,
}

impl BackgroundJobKind {
    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Monitor => "monitor",
            Self::Agent => "agent",
        }
    }
}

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
    /// marked it stopped (a job of an earlier engine process).
    Stopped,
    /// A Monitor that ran out its time.
    Expired,
    /// An end the engine named in a way this build does not know.
    #[serde(other)]
    Ended,
}

impl JobEnd {
    /// The end a task notification's `<status>` names.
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

    /// Wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
            Self::Stopped => "stopped",
            Self::Expired => "expired",
            Self::Ended => "ended",
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes &bool"
)]
fn is_false(value: &bool) -> bool {
    !*value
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
                $variant {
                    $(
                        $(#[doc = $fdoc])*
                        $field : $fty
                    ),*
                }
            ),*
        }

        #[derive(Serialize)]
        #[serde(tag = "name", content = "detail")]
        enum EventKindSer<'a> {
            $(
                #[serde(rename = $wire)]
                $variant {
                    $(
                        $(#[serde($($fserde)*)])?
                        $field : &'a $fty
                    ),*
                }
            ),*
        }

        impl<'a> From<&'a EventKind> for EventKindSer<'a> {
            fn from(kind: &'a EventKind) -> Self {
                match kind {
                    $(
                        EventKind::$variant { $($field),* } => Self::$variant { $($field),* },
                    )*
                }
            }
        }

        #[derive(Deserialize)]
        #[serde(tag = "name", content = "detail")]
        enum EventKindDe {
            $(
                #[serde(rename = $wire)]
                $variant {
                    $(
                        $(#[serde($($fserde)*)])?
                        $field : $fty
                    ),*
                }
            ),*
        }

        impl From<EventKindDe> for EventKind {
            fn from(kind: EventKindDe) -> Self {
                match kind {
                    $(
                        EventKindDe::$variant { $($field),* } => Self::$variant { $($field),* },
                    )*
                }
            }
        }
    };
}

define_event_kind! {
/// Source-independent event vocabulary. Wire names are stable.
pub enum EventKind {
    /// A native engine session started or resumed. The Bridge records a
    /// new session before its engine starts, without a version; each
    /// execution's first transcript line that names the engine's version
    /// records the session again with it (a resume included).
    #[serde(rename = "session.native_started")]
    NativeSessionStarted {
        /// Engine that owns the native session: [`ENGINE`].
        engine: String,
        /// Native session identifier, used for resume.
        native_session_id: String,
        /// Transcript path when the engine reports one.
        transcript_path: Option<String>,
        /// The engine's version, as its transcript names it (Claude Code's
        /// `version` field); unset when not read yet, and in records from
        /// before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_version: Option<String>,
    },
    /// The engine compacted the native session's context (Claude Code's
    /// `compact_boundary` line): the session goes on, but what it held of
    /// its earlier turns is now a summary. A coordinator that compacted is
    /// re-grounded at its next idle prompt (crate spawn-cli's dispatcher),
    /// the way a changed charter is typed in.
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
    /// (`message_marker`): the command is a message whose
    /// taking the transcript says. Written after the text is staged and
    /// before its `typing` step, keyed `cmd_<id>:message`, and only by a
    /// Bridge that types the marker: a command typed by an older Spawn has
    /// none, and is never read as a message not taken.
    #[serde(rename = "message.typed")]
    MessageTyped {
        /// The command whose text carried the marker.
        command_id: CommandId,
    },
    /// A transcript's user line (a prompt, not a tool result) held the
    /// marker of a command: the engine took that message. Keyed by the
    /// line and the command, so a line read again records nothing; a line
    /// written twice is two. Beside the line's `message.received`.
    #[serde(rename = "message.taken")]
    MessageTaken {
        /// The command the marker names.
        command_id: CommandId,
    },
    /// The agent answered a message by its id (`spawn ack <id>
    /// done|declined [<why>]` in its own pane, read by the loop from its
    /// workspace), or a task's report answered the message that delivered
    /// it. In the message's session, keyed `<id>:acted`: the first answer
    /// stands, a later one records nothing.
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
        /// trace: a command's first line, a file path, a pattern
        /// ([`crate::ingest::tool_summary`]). Credentials are redacted and it
        /// is at most [`crate::ingest::TOOL_SUMMARY_CHARS`] characters. None
        /// for a tool without one, and in every event recorded before it was.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// The summary is the call's whole input, unredacted and uncut (a
        /// one-line command, a Read's file and range, a Glob): two calls
        /// with the same summary are the same call, and a reader may fold
        /// them (`×N`). False when the summary leaves input out, and in
        /// every event recorded before it was.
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
        /// transcript reader ([`crate::ingest::MAX_OUTPUT_PREVIEW_CHARS`]).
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
    /// execution's transcript (crate::ingest's `claude_usage`): the engine
    /// writes one line per content block, each repeating the message's id,
    /// model and usage, so the event is keyed by the message id and its four
    /// counts. A repeat appends nothing, and a line with a larger usage is
    /// one more event the cost step folds into the same message (its largest
    /// usage, its earliest time). The cost step prices it (crate spawn-cli,
    /// `cost`).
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
    ///
    /// Claude Code fails a turn by writing an API error line to its
    /// transcript and waiting at its prompt: nothing ends the execution,
    /// so this record is what says a turn failed with a model cause. It
    /// keeps the engine's own tags so a recovery can tell a model outage
    /// from an expired login from an exhausted context without reading the
    /// text (crate::ingest's `claude_line`).
    #[serde(rename = "turn.failed")]
    TurnFailed {
        /// The error text the engine showed, truncated (the line's
        /// `message.content[].text`).
        error: String,
        /// The engine's `apiErrorStatus`: the HTTP status of the failed
        /// request (529, 503, 429, 401, 400, ...).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<i64>,
        /// The engine's `error` tag: `overloaded`, `rate_limit`,
        /// `server_error`, `authentication_failed`, `invalid_request`,
        /// `unknown`, ...
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
    },
    /// The agent started a background job ([`BackgroundJobKind`]), read from its
    /// transcript: the job's id as the engine named it. When it started is
    /// the record's time. A job is open only within its execution: the
    /// execution's end (or the start of the next, a resume) closes it. An
    /// Agent resumed under its id starts again: the job is open when its
    /// latest start has no later end.
    #[serde(rename = "job.started")]
    JobStarted {
        /// The engine's task id (`b8w03og7k`, an Agent's `a5e451ae390ad7923`).
        job_id: String,
        /// Bash, Monitor or Agent.
        kind: BackgroundJobKind,
    },
    /// A background job ended, read from the transcript: the engine's
    /// notification of it, or the agent's `TaskStop` that succeeded. When it
    /// ended is the record's time. It ends the job's latest start before it.
    #[serde(rename = "job.ended")]
    JobEnded {
        /// The engine's task id.
        job_id: String,
        /// How it ended.
        how: JobEnd,
    },
    /// An execution started in a terminal against a workspace. The
    /// terminal is [`crate::id::TerminalName::for_execution`] of the event's
    /// execution, so it is not recorded; a record that still names it reads
    /// as before.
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
        /// (a resumed session's file holds the earlier executions' lines):
        /// the execution's lines are the ones after it. Left out for a
        /// transcript that did not exist yet, and by records made before it
        /// was kept (read from the start of the file).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript_from: Option<u64>,
        /// What the engine was launched with, no secret in it
        /// ([`LaunchSummary`]). Left out when it says nothing, and by
        /// records made before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<LaunchSummary>,
    },
    /// The execution's terminal started, on this terminal server: the
    /// server that ran the execution, by its identity
    /// ([`crate::port::TerminalServer`]). Recorded after the start, since
    /// the start may be what started the server. The recovery tells a host
    /// restart by it: the execution's server is gone when none answers or
    /// the one that answers is another (crate `spawn-cli`'s `recover`).
    /// Left out by a host that cannot tell its server, and by executions
    /// started before it was kept.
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
        /// SIGKILL): the runner writes it to the exit file beside the
        /// status (`crate::bridge`, "the end's cause and the signal"). An
        /// engine the OS killed has no exit code, so without this every
        /// kill reads as a clean exit with no code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// What the Bridge saw when it ended an execution no runner of its
        /// own ran any more: the terminal gone, or there and hosting no
        /// runner ([`crate::port::Runner`]), and a stop or start that found
        /// it so. Left out when there is nothing to tell (an exit, a stop of
        /// a running engine), and by records made before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
    },
    /// An ending execution's final checkpoint committed and its terminal is
    /// gone; the unmount comes next. An end recovered after this record
    /// does not checkpoint again (the workspace may be gone already): it
    /// unmounts and records `execution.ended`.
    #[serde(rename = "execution.unmounting")]
    ExecutionUnmounting {},
    /// A step of a command's handling ([`CommandStep`]), keyed
    /// `cmd_<id>:<step>`: written before the effect for an intent
    /// (`typing`), after it for a completion.
    #[serde(rename = "command.step")]
    CommandStepped {
        /// The command.
        command_id: CommandId,
        /// The step.
        step: CommandStep,
        /// For [`CommandStep::Mounted`] and [`CommandStep::MountReleased`]:
        /// the workspace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceId>,
    },
    /// The end of an execution kept failing: its final checkpoint, or its
    /// kill, which the runner outlived (`error` says which). The workspace
    /// stays mounted with everything it holds, and the Bridge retries the
    /// end at a slow interval until it gets through or a `discard` command
    /// gives the work up. Written once per
    /// execution; it asks for attention until `execution.ended`.
    #[serde(rename = "execution.end_stalled")]
    ExecutionEndStalled {
        /// How the execution was ending.
        cause: EndCause,
        /// Process exit code when the OS reported one.
        exit_code: Option<i32>,
        /// End attempts that failed so far (final checkpoints, or kills the
        /// runner outlived).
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
    /// workspace was mounted, and made it again from the workspace
    /// (objective 205): `artifact` is the branch's new head, `parent` what it
    /// was made on (what was published of the branch, or the store's main;
    /// null with neither). The checkpoint's own `artifact.committed` of the
    /// same commit follows it.
    #[serde(rename = "artifact.branch_recreated")]
    ArtifactBranchRecreated {
        /// The made-again commit.
        artifact: ArtifactRef,
        /// What it was made on, if anything.
        parent: Option<CommitId>,
    },
    /// One transcript's pass to the transcript archive copied nothing
    /// (objective 179), for a reason other than the one recorded last: the
    /// error as the loop's warning says it (paths and errors, never a
    /// value), at most [`ARCHIVE_REASON_MAX`] characters. Recorded by the
    /// Bridge on a change only; objective 193's alert reads it.
    #[serde(rename = "archive.failed")]
    ArchiveFailed {
        /// The engine's native session id: which transcript.
        native: String,
        /// Why the pass copied nothing.
        reason: String,
    },
    /// The first pass that copied a transcript after an `archive.failed` of
    /// it (objective 179): `copied` is how far the transcript's offset
    /// moved in that pass.
    #[serde(rename = "archive.resumed")]
    ArchiveResumed {
        /// The engine's native session id: which transcript.
        native: String,
        /// How far that pass moved the transcript's archived offset.
        copied: u64,
    },
    /// Merging the source's `main` into an agent's branch conflicted: the
    /// branch stayed as it was.
    #[serde(rename = "merge.conflicted")]
    MergeConflicted {
        /// Conflicting paths.
        files: Vec<String>,
        /// The agent's mounted workspace holds the merge with conflict
        /// markers in `files`, `main` pending as the second parent of the
        /// checkpoint that resolves them (a merge between turns: a `conflict`
        /// verdict or a task's delivery). False: nothing changed (a start or
        /// resume, which merges only cleanly, or a conflict markers cannot
        /// show).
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
    /// landing fact. The record's `type` names it; the database folds the
    /// records into the `mission_*` tables (docs/fleet-architecture.md
    /// §10.1). It belongs to no agent, so nothing observes or bridges it.
    #[serde(rename = "control.recorded")]
    ControlRecorded {
        /// The record, `{"type": ..., ...}`.
        record: serde_json::Value,
    },
    /// One fact of a node (multi-host): its join, drain, undrain, removal,
    /// or the loop's heartbeat, lost and back. `spawn_node_record` appends
    /// it to `session_control` under this name, outside the control fold
    /// (`spawn_control_refold` reads only `control.recorded`). It belongs
    /// to no agent, so nothing observes or bridges it; every global reader
    /// must still decode it, or one `spawn node add` stalls them all.
    #[serde(rename = "node.recorded")]
    NodeRecorded {
        /// The record, `{"type": "node.<fact>", "name": ..., ...}`.
        record: serde_json::Value,
    },
    /// One change to the grading catalog (docs/agent-grading.md): a
    /// `preset.*` record of the control session, outside the control fold
    /// (`spawn_control_refold` reads only `control.recorded`); the
    /// database folds it into `grading_presets` (`spawn_grading_refold`).
    /// Like a control record it belongs to no agent.
    #[serde(rename = "grading.recorded")]
    GradingRecorded {
        /// The record, `{"type": "preset.…", ...}`.
        record: serde_json::Value,
    },
    /// Global agent runtime event fused from PTY, native-session, and control sources
    /// and persisted into the append-only event ledger (`Wave-AR AR-4C`).
    /// Read-only multi-source fused agent observation ingested for audit/ledger
    /// persistence (`Wave-AR AR-4C`). Written to an isolated deterministic terminal
    /// ledger session (`session_term_<slug>_<hash16>`) and ignored by Observer.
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
    /// Written to an isolated deterministic terminal ledger session and ignored by Observer.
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

/// Every active dotted wire name emitted by [`EventKind::name`].
pub const ACTIVE_EVENT_NAMES: &[&str] = &[
    "session.native_started",
    "session.compacted",
    "session.linked",
    "message.received",
    "message.typed",
    "message.taken",
    "message.acted",
    "tool.started",
    "tool.completed",
    "tool.failed",
    "turn.stopped",
    "model.usage",
    "turn.failed",
    "job.started",
    "job.ended",
    "execution.started",
    "execution.terminal_started",
    "execution.ended",
    "execution.end_stalled",
    "execution.unmounting",
    "command.step",
    "artifact.committed",
    "artifact.branch_recreated",
    "merge.conflicted",
    "archive.failed",
    "archive.resumed",
    "command.accepted",
    "command.finished",
    "screen.observed",
    "observation.recorded",
    "control.recorded",
    "node.recorded",
    "grading.recorded",
    "agent.observed",
    "agent.queue_updated",
];

impl EventKind {
    /// Compile-time exhaustive mapping from every [`EventKind`] variant to its
    /// stable dotted wire name.
    pub const fn wire_name(&self) -> &'static str {
        match self {
            Self::NativeSessionStarted { .. } => "session.native_started",
            Self::SessionCompacted { .. } => "session.compacted",
            Self::SessionLinked { .. } => "session.linked",
            Self::MessageReceived {} => "message.received",
            Self::MessageTyped { .. } => "message.typed",
            Self::MessageTaken { .. } => "message.taken",
            Self::MessageActed { .. } => "message.acted",
            Self::ToolStarted { .. } => "tool.started",
            Self::ToolCompleted { .. } => "tool.completed",
            Self::ToolFailed { .. } => "tool.failed",
            Self::TurnStopped { .. } => "turn.stopped",
            Self::ModelUsage { .. } => "model.usage",
            Self::TurnFailed { .. } => "turn.failed",
            Self::JobStarted { .. } => "job.started",
            Self::JobEnded { .. } => "job.ended",
            Self::ExecutionStarted { .. } => "execution.started",
            Self::TerminalStarted { .. } => "execution.terminal_started",
            Self::ExecutionEnded { .. } => "execution.ended",
            Self::ExecutionEndStalled { .. } => "execution.end_stalled",
            Self::ExecutionUnmounting {} => "execution.unmounting",
            Self::CommandStepped { .. } => "command.step",
            Self::ArtifactCommitted { .. } => "artifact.committed",
            Self::ArtifactBranchRecreated { .. } => "artifact.branch_recreated",
            Self::MergeConflicted { .. } => "merge.conflicted",
            Self::ArchiveFailed { .. } => "archive.failed",
            Self::ArchiveResumed { .. } => "archive.resumed",
            Self::CommandAccepted { .. } => "command.accepted",
            Self::CommandFinished { .. } => "command.finished",
            Self::ScreenObserved { .. } => "screen.observed",
            Self::ObservationRecorded { .. } => "observation.recorded",
            Self::ControlRecorded { .. } => "control.recorded",
            Self::NodeRecorded { .. } => "node.recorded",
            Self::GradingRecorded { .. } => "grading.recorded",
            Self::AgentObserved { .. } => "agent.observed",
            Self::AgentQueueUpdated { .. } => "agent.queue_updated",
        }
    }

    /// Stable dotted wire name.
    pub const fn name(&self) -> &'static str {
        self.wire_name()
    }

    /// Whether `name` is one of the active [`EventKind`] wire names in this build,
    /// backed by [`EventKind`]'s serde deserializer when omitted from [`ACTIVE_EVENT_NAMES`].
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
    /// or grading record) rather than a fact about an agent's session.
    pub fn is_control(&self) -> bool {
        matches!(
            self,
            Self::ControlRecorded { .. } | Self::NodeRecorded { .. } | Self::GradingRecorded { .. }
        )
    }

    /// Checkpoint the Bridge must take after this event, if any.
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

#[cfg(test)]
mod tests {
    use super::{BackgroundJobKind, EventKind};
    use serde_json::json;

    /// A background job's kind keeps its wire name (`job.started`'s
    /// `kind`, which `/api/attention` shows): `bash`, `monitor`, `agent`,
    /// read back to the same kind and named the same by `as_str`.
    #[test]
    fn a_background_job_kind_keeps_its_wire_name() {
        for (kind, wire) in [
            (BackgroundJobKind::Bash, "bash"),
            (BackgroundJobKind::Monitor, "monitor"),
            (BackgroundJobKind::Agent, "agent"),
        ] {
            assert_eq!(serde_json::to_value(kind).expect("writes"), json!(wire));
            assert_eq!(kind.as_str(), wire);
            assert_eq!(
                serde_json::from_value::<BackgroundJobKind>(json!(wire)).expect("reads"),
                kind
            );
        }
        let started =
            json!({"name": "job.started", "detail": {"job_id": "b8w03og7k", "kind": "bash"}});
        let kind: EventKind = serde_json::from_value(started.clone()).expect("job.started reads");
        assert_eq!(serde_json::to_value(&kind).expect("writes"), started);
    }

    #[test]
    fn a_node_record_decodes_as_a_control_session_event() {
        let wire = json!({"name": "node.recorded",
                          "detail": {"record": {"type": "node.heartbeat", "name": "runner",
                                                "join": 7, "load1": 0.5}}});
        let kind: EventKind = serde_json::from_value(wire.clone()).expect("node.recorded decodes");
        assert!(
            matches!(&kind, EventKind::NodeRecorded { record } if record["type"] == "node.heartbeat")
        );
        assert_eq!(kind.name(), "node.recorded");
        assert!(kind.is_control());
        assert!(kind.checkpoint_reason().is_none());
        assert_eq!(serde_json::to_value(&kind).expect("encodes"), wire);
    }

    #[test]
    fn active_event_names_excludes_retired_events_and_is_unique() {
        let retired = [
            "session.native_ended",
            "notice.typed",
            "notice.received",
            "notification.received",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for name in super::ACTIVE_EVENT_NAMES {
            assert!(
                !retired.contains(name),
                "ACTIVE_EVENT_NAMES must not contain retired event {name}"
            );
            assert!(seen.insert(*name), "duplicate active event name {name}");
        }
        for name in retired {
            let wire = json!({"name": name, "detail": {}});
            assert!(
                serde_json::from_value::<EventKind>(wire).is_err(),
                "retired event {name} must not decode as EventKind"
            );
        }
    }

    fn session_message_and_tool_samples() -> Vec<EventKind> {
        use crate::id::{CommandId, SessionId};

        vec![
            EventKind::NativeSessionStarted {
                engine: super::ENGINE.to_string(),
                native_session_id: "native_1".to_string(),
                transcript_path: None,
                engine_version: None,
            },
            EventKind::SessionCompacted {
                trigger: Some("auto".to_string()),
                pre_tokens: Some(150_000),
            },
            EventKind::SessionLinked {
                parent_session_id: SessionId::new("session_parent").expect("parent"),
            },
            EventKind::MessageReceived {},
            EventKind::MessageTyped {
                command_id: CommandId(1),
            },
            EventKind::MessageTaken {
                command_id: CommandId(1),
            },
            EventKind::MessageActed {
                command_id: CommandId(1),
                outcome: "done".to_string(),
                why: None,
            },
            EventKind::ToolStarted {
                tool_name: "Bash".to_string(),
                tool_use_id: "tool_1".to_string(),
                summary: None,
                summary_whole: false,
            },
            EventKind::ToolCompleted {
                tool_use_id: "tool_1".to_string(),
                duration_ms: Some(5),
                output_preview: Some("ok".to_string()),
            },
            EventKind::ToolFailed {
                tool_use_id: "tool_1".to_string(),
                error: "err".to_string(),
            },
        ]
    }

    fn turn_job_and_execution_samples() -> Vec<EventKind> {
        use super::{CommandStep, ENGINE, EndCause, Fork, JobEnd, LaunchSummary, ModelProfile};
        use crate::id::{CommandId, CommitId, WorkspaceId};
        use crate::port::TerminalServer;

        let commit = CommitId::new("0123456789abcdef0123456789abcdef01234567").expect("commit");
        vec![
            EventKind::TurnStopped {
                input_tokens: Some(1),
                output_tokens: Some(2),
            },
            EventKind::ModelUsage {
                message_id: "msg_1".to_string(),
                model: "claude".to_string(),
                at_ms: 1000,
                input_tokens: 1,
                output_tokens: 2,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
            },
            EventKind::TurnFailed {
                error: "err".to_string(),
                status: None,
                error_kind: None,
            },
            EventKind::JobStarted {
                job_id: "job_1".to_string(),
                kind: BackgroundJobKind::Bash,
            },
            EventKind::JobEnded {
                job_id: "job_1".to_string(),
                how: JobEnd::Completed,
            },
            EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/workspaces/1").expect("ws"),
                command_id: CommandId(1),
                fork: Some(Fork {
                    from: "main".to_string(),
                    commit,
                }),
                model: ModelProfile::Default,
                transcript_from: None,
                launch: Some(LaunchSummary::default()),
            },
            EventKind::TerminalStarted {
                server: TerminalServer {
                    pid: 1,
                    started_at_ms: 1000,
                },
            },
            EventKind::ExecutionEnded {
                cause: EndCause::Exited,
                exit_code: Some(0),
                signal: None,
                evidence: None,
            },
            EventKind::ExecutionUnmounting {},
            EventKind::CommandStepped {
                command_id: CommandId(1),
                step: CommandStep::Typing,
                workspace: None,
            },
            EventKind::ExecutionEndStalled {
                cause: EndCause::Lost,
                exit_code: None,
                failures: 1,
                error: "stalled".to_string(),
            },
        ]
    }

    fn artifact_command_and_control_samples() -> Vec<EventKind> {
        use super::{ArtifactRef, CheckpointReason, SessionSeq};
        use crate::id::{BranchName, CommandId, CommitId};
        use crate::observation::{Confidence, Observation, SemanticState};
        use crate::screen::ScreenState;

        let commit = CommitId::new("0123456789abcdef0123456789abcdef01234567").expect("commit");
        let branch = BranchName::new("agent_test").expect("branch");
        let artifact = ArtifactRef {
            project: "proj".to_string(),
            branch,
            commit: commit.clone(),
        };
        let observation = Observation {
            state: SemanticState::Working,
            reason: None,
            based_on_seq: SessionSeq(1),
            confidence: Confidence::ZERO,
            judge: "rules".to_string(),
            ambiguity: None,
            rules_state: None,
            probabilities: None,
            needs_human: None,
            stuck: None,
            latency_ms: None,
            attention: false,
            evidence: None,
            attention_reason: None,
            human_question: None,
            fingerprint: None,
        };
        vec![
            EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: artifact.clone(),
                files: Vec::new(),
            },
            EventKind::ArtifactBranchRecreated {
                artifact,
                parent: Some(commit),
            },
            EventKind::ArchiveFailed {
                native: "native_1".to_string(),
                reason: "err".to_string(),
            },
            EventKind::ArchiveResumed {
                native: "native_1".to_string(),
                copied: 10,
            },
            EventKind::MergeConflicted {
                files: vec!["a.rs".to_string()],
                marked: false,
            },
            EventKind::CommandAccepted {
                command_id: CommandId(1),
            },
            EventKind::CommandFinished {
                command_id: CommandId(1),
                succeeded: true,
                error: None,
            },
            EventKind::ScreenObserved {
                state: ScreenState::Ready,
                evidence: ">".to_string(),
            },
            EventKind::ObservationRecorded { observation },
            EventKind::ControlRecorded {
                record: json!({"type": "mission.added"}),
            },
            EventKind::NodeRecorded {
                record: json!({"type": "node.heartbeat"}),
            },
            EventKind::GradingRecorded {
                record: json!({"type": "preset.created"}),
            },
            EventKind::AgentObserved {
                terminal_address: "t1".to_string(),
                managed_session_id: None,
                engine: Some("claude".to_string()),
                native_session_id: Some("native-1".to_string()),
                fidelity: "session_enriched".to_string(),
                origins: vec!["native_session".to_string()],
                event_kind: "turn_started".to_string(),
                summary: Some("turn started".to_string()),
                observed_at_ms: Some(1000),
                metadata: json!({"turn_id": "t1"}),
            },
            EventKind::AgentQueueUpdated {
                terminal_address: "t1".to_string(),
                managed_session_id: None,
                queue_id: 1,
                action: "queued".to_string(),
                mode: "queue".to_string(),
                status: "queued".to_string(),
                principal: "human".to_string(),
                summary: Some("hello".to_string()),
                error: None,
            },
        ]
    }

    fn all_event_kind_samples() -> Vec<EventKind> {
        let mut samples = session_message_and_tool_samples();
        samples.extend(turn_job_and_execution_samples());
        samples.extend(artifact_command_and_control_samples());
        samples
    }

    fn serde_variant_names_from_probe() -> std::collections::BTreeSet<String> {
        let err = serde_json::from_value::<EventKind>(json!({ "name": "__variant_probe__" }))
            .expect_err("probe name must be rejected");
        let msg = err.to_string();
        assert!(
            msg.starts_with("unknown variant `__variant_probe__`, expected one of "),
            "unexpected serde unknown variant format: {msg}"
        );
        let (_, list) = msg
            .split_once("expected one of ")
            .expect("expected one of list");
        let mut names = std::collections::BTreeSet::new();
        let mut rest = list;
        while let Some((_, after_open)) = rest.split_once('`') {
            let Some((variant, after_close)) = after_open.split_once('`') else {
                break;
            };
            names.insert(variant.to_string());
            rest = after_close;
        }
        names
    }

    #[test]
    fn is_known_name_matches_every_event_kind_variant_and_rejects_unknown() {
        let mut seen = std::collections::BTreeSet::new();
        for kind in all_event_kind_samples() {
            let wire_name = kind.wire_name();
            assert_eq!(kind.name(), wire_name);
            let wire = serde_json::to_value(&kind).expect("serialize EventKind");
            assert_eq!(wire["name"].as_str(), Some(wire_name));
            let decoded: EventKind = serde_json::from_value(wire).expect("deserialize EventKind");
            assert_eq!(decoded.wire_name(), wire_name);
            assert!(
                EventKind::is_known_name(wire_name),
                "is_known_name must accept active event {wire_name}"
            );
            seen.insert(wire_name);
        }
        let active: std::collections::BTreeSet<&str> =
            super::ACTIVE_EVENT_NAMES.iter().copied().collect();
        let serde_owned = serde_variant_names_from_probe();
        let serde_names: std::collections::BTreeSet<&str> =
            serde_owned.iter().map(String::as_str).collect();
        assert_eq!(
            serde_names, active,
            "ACTIVE_EVENT_NAMES must stay identical to EventKind's serde variants"
        );
        assert_eq!(
            seen, active,
            "all_event_kind_samples must cover every EventKind variant"
        );
        for unknown in [
            "future.v99_event",
            "invented.corrupt_event",
            "bogus.unknown",
            "session.native_ended",
            "notice.typed",
            "notice.received",
            "notification.received",
            "",
            "message",
            "Message.Received",
            "message..received",
            ".message.received",
            "message.received.",
            "BAD NAME!",
        ] {
            assert!(
                !EventKind::is_known_name(unknown),
                "is_known_name must reject unknown/invalid event {unknown:?}"
            );
        }
    }

    #[test]
    fn every_event_kind_wire_tag_is_unique_and_dotted() {
        let probe = serde_variant_names_from_probe();
        assert_eq!(
            probe.len(),
            super::ACTIVE_EVENT_NAMES.len(),
            "ACTIVE_EVENT_NAMES must contain no duplicate wire tags"
        );
        for name in &probe {
            let Some((domain, action)) = name.split_once('.') else {
                panic!("EventKind wire tag {name:?} must be <domain>.<action>");
            };
            assert!(
                !domain.is_empty() && !action.is_empty() && !action.contains('.'),
                "EventKind wire tag {name:?} must have exactly two dot-separated segments"
            );
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'.'),
                "EventKind wire tag {name:?} must use lowercase ASCII snake_case segments"
            );
        }
    }

    #[test]
    fn unit_struct_event_kinds_preserve_wire_json_without_detail() {
        for (kind, wire_name) in [
            (EventKind::MessageReceived {}, "message.received"),
            (EventKind::ExecutionUnmounting {}, "execution.unmounting"),
        ] {
            let encoded = serde_json::to_value(&kind).expect("serialize");
            assert_eq!(encoded, json!({"name": wire_name}));
            assert_eq!(
                serde_json::from_value::<EventKind>(json!({"name": wire_name}))
                    .expect("decode without detail"),
                kind
            );
            assert_eq!(
                serde_json::from_value::<EventKind>(json!({"name": wire_name, "detail": {}}))
                    .expect("decode with empty detail"),
                kind
            );
            assert_eq!(
                serde_json::from_value::<EventKind>(json!({"name": wire_name, "detail": null}))
                    .expect("decode with null detail"),
                kind
            );
            assert!(
                serde_json::from_value::<EventKind>(json!({"name": wire_name, "detail": 123}))
                    .is_err(),
                "corrupt detail must fail closed for {wire_name}"
            );
        }
    }

    #[test]
    fn a_closed_end_cause_keeps_its_wire_names() {
        for (variant, expected) in [
            (super::EndCause::Exited, "exited"),
            (super::EndCause::Stopped, "stopped"),
            (super::EndCause::Lost, "lost"),
        ] {
            let wire = serde_json::to_value(variant).expect("serialize EndCause");
            assert_eq!(wire.as_str(), Some(expected));
            let back: super::EndCause = serde_json::from_value(wire).expect("deserialize EndCause");
            assert_eq!(back, variant);
        }
        for bad in ["EXITED", "Stopped", "crashed", "killed", ""] {
            assert!(
                serde_json::from_value::<super::EndCause>(json!(bad)).is_err(),
                "EndCause must reject {bad:?}"
            );
        }
    }
}
