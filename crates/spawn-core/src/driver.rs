//! Agent drivers: what the Bridge needs to know about one engine (issue

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bridge::{
    ModelRelay, claude_arguments, claude_session_id, claude_settings_with_model,
    transcript_path as claude_transcript_path,
};
use crate::event::{EventKind, ModelProfile};
use crate::id::{ExecutionId, WorkspaceId};
use crate::ingest::{
    Normalized, agy_line, claude_line, claude_usage, claude_version, tool_summary,
};
use crate::message::markers;
use crate::redact::redact;
use crate::screen::{
    AGY_TRUST_KEYS, ScreenReading, ScreenState, agy_unknown_model, claude_trust_answer,
    drop_agy_account_lines, drop_claude_passive_toasts, holds_email, is_agy_trust_dialog,
    read_agy_screen, read_claude_screen, strip_ansi, tail_lines,
};

/// The engine a record or a command that names none runs, and the one an
pub const DEFAULT: &str = crate::event::ENGINE;

/// How an engine's native session gets its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionBinding {
    /// The Bridge names it before the engine starts
    Assigned,
    /// The engine names it, and its output or host reports which
    Reported,
}

/// Where the Bridge reads a turn's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnSource {
    /// The engine's transcript says it; the screen confirms it.
    Transcript,
    /// Only the screen says it.
    Screen,
}

/// What keeps an engine off the host's credentials besides the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// Deny rules the engine enforces, handed over at launch (Claude Code's
    Settings,
    /// Nothing of the engine's own: the sandbox alone, which is a
    Sandbox,
}

/// What an engine is like, for the Bridge and the pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverTraits {
    /// How its native session gets its id.
    pub session: SessionBinding,
    /// Where a turn's end is read.
    pub turns: TurnSource,
    /// What keeps it off the host's credentials.
    pub guard: Guard,
}

/// Where an engine lives on the terminal host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineHome {
    /// The engine's executable.
    pub program: String,
    /// The directory its session transcripts go to, as the terminal host
    pub sessions: String,
    /// The model it runs, by the engine's own label, when the engine is
    pub model: Option<String>,
    /// Optional off-home data root (`SPAWN_AGY_DATA_DIR`) where per-worker
    pub data_dir: Option<String>,
    /// Whether each worker gets an isolated `brain/` directory under
    pub isolate_brain: bool,
}

/// Sanitize a worker id or workspace basename into a safe single path
#[must_use]
pub fn sanitize_worker_key(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "worker".to_string()
    } else {
        sanitized
    }
}

fn clean_root_path(raw: &str) -> std::path::PathBuf {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        std::path::PathBuf::from("/")
    } else {
        std::path::PathBuf::from(trimmed)
    }
}

impl EngineHome {
    /// The deterministic per-worker `brain/` directory under [`Self::data_dir`]
    #[must_use]
    pub fn worker_brain_dir(&self, worker_id: &str) -> Option<std::path::PathBuf> {
        let root = self
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())?;
        if !self.isolate_brain {
            return None;
        }
        Some(
            clean_root_path(root)
                .join("workers")
                .join(sanitize_worker_key(worker_id))
                .join("home")
                .join("brain"),
        )
    }

    /// The shared `brain/` directory under [`Self::data_dir`] when `data_dir`
    #[must_use]
    pub fn shared_brain_dir(&self) -> Option<std::path::PathBuf> {
        let root = self
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())?;
        (!self.isolate_brain).then(|| clean_root_path(root).join("brain"))
    }

    /// All transcript roots associated with this engine home, for credential
    #[must_use]
    pub fn transcript_roots(&self, worker_id: Option<&str>) -> Vec<std::path::PathBuf> {
        let mut roots = vec![std::path::PathBuf::from(&self.sessions)];
        if let Some(root) = self
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            let root_path = clean_root_path(root);
            let extra = if let Some(worker_id) = worker_id {
                if self.isolate_brain {
                    vec![
                        root_path
                            .join("workers")
                            .join(sanitize_worker_key(worker_id))
                            .join("home"),
                    ]
                } else {
                    vec![root_path.join("brain")]
                }
            } else {
                vec![root_path.join("workers"), root_path.join("brain")]
            };
            for path in extra {
                if !roots.contains(&path) {
                    roots.push(path);
                }
            }
        }
        roots
    }
}

/// The engine's native session for one launch: exactly one of three, so a
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSession<'a> {
    /// A new session the engine names itself (agy, Codex) or, for an
    Unnamed,
    /// A new session with the id the Bridge assigned via [`AgentDriver`]'s
    New(&'a str),
    /// The earlier session with this id, resumed.
    Resume(&'a str),
}

impl<'a> NativeSession<'a> {
    /// The id of the session resumed, for an engine that only takes an id
    pub fn resumed(self) -> Option<&'a str> {
        match self {
            NativeSession::Resume(id) => Some(id),
            NativeSession::Unnamed | NativeSession::New(_) => None,
        }
    }
}

/// What one launch asks of an engine, decided by the Bridge.
#[derive(Debug, Clone, Copy)]
pub struct EngineLaunch<'a> {
    /// The native session: unnamed, new with an assigned id, or resumed.
    pub session: NativeSession<'a>,
    /// The model relay the engine goes through: the reachable one, or none.
    pub relay: Option<&'a ModelRelay>,
    /// The models it runs on.
    pub profile: ModelProfile,
    /// The engine's own configuration directory, when resolved (`CLAUDE_CONFIG_DIR`
    pub config_dir: Option<&'a str>,
    /// The directory it starts in (the workspace), which an engine that
    pub cwd: Option<&'a str>,
    /// The model it runs, by the engine's own label, for an engine told
    pub model: Option<&'a str>,
}

/// How to start an engine: the Bridge runs `program` with `arguments`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// The engine's executable.
    pub program: String,
    /// Its arguments; never the prompt, which is typed into the pane.
    pub arguments: Vec<String>,
    /// Variables the engine needs on top of the Bridge's; none for Claude
    pub environment: Vec<(String, String)>,
    /// The engine's inline settings, as `arguments` carry them (empty for
    pub settings: String,
}

/// What one transcript line says.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LineFacts {
    /// Its events, a model call's usage first.
    pub events: Vec<Normalized>,
    /// The engine version it names.
    pub version: Option<String>,
}

/// A pending agy tool call that asks to cancel or kill background work,
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingCancel {
    /// `manage_task` killing, cancelling, or stopping a specific task id.
    Task {
        /// Task identifier named in the tool call arguments.
        job_id: String,
        /// End reason recorded if the call succeeds.
        how: crate::event::JobEnd,
    },
    /// `manage_subagents` killing specific subagent conversation ids.
    Subagents {
        /// Subagent conversation identifiers named in the tool call arguments.
        ids: Vec<String>,
        /// End reason recorded if the call succeeds.
        how: crate::event::JobEnd,
    },
    /// `manage_subagents` killing all active subagents (`Action: "kill_all"`).
    AllSubagents {
        /// End reason recorded if the call succeeds.
        how: crate::event::JobEnd,
    },
}

/// What a driver keeps between the lines of one transcript. Claude Code's
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineCursor {
    /// Lines read through this cursor.
    pub lines: u64,
    /// The native session whose transcript this is: the first part of the
    pub native: String,
    /// agy's tool calls whose result has not come yet: the step that made
    pub pending_tools: Vec<(u64, usize)>,
    /// agy's pending kill/cancel calls, keyed by `(step_index, call_index)`
    pub pending_cancels: std::collections::BTreeMap<(u64, usize), PendingCancel>,
    /// agy's background jobs started and not reported finished
    pub open_jobs: std::collections::BTreeSet<String>,
    /// agy's subagents created and not reported back (their conversation
    pub open_subagents: std::collections::BTreeSet<String>,
    /// agy's background jobs and subagents already closed through this cursor,
    pub closed_jobs: std::collections::BTreeSet<String>,
    /// The step of the last agy line read: steps an interrupt left out
    pub last_step: Option<u64>,
}

impl LineCursor {
    /// Whether agy work the transcript opened is still open: a background
    pub fn work_open(&self) -> bool {
        !self.open_jobs.is_empty() || !self.open_subagents.is_empty()
    }
}

/// Declarative startup trust dialog resolver (`#113` D1).
#[derive(Debug, Clone, Copy)]
pub struct StartupDialogRule {
    /// Pure classifier returning the keys (tmux / Herdr names) to press when the
    /// trailing pane shows a startup trust dialog.
    pub answer: fn(&str) -> Option<&'static [&'static str]>,
}

/// Declarative fatal startup refusal evaluation rule (`#113` D1).
#[derive(Debug, Clone, Copy)]
pub enum StartRefusalRule {
    /// This engine defines no deterministic startup refusal rule.
    None,
    /// Match lowercased substrings against the trailing non-empty masked lines.
    TailNeedles {
        /// Lowercased substrings that cause immediate startup refusal.
        needles: &'static [&'static str],
        /// Error prefix prepended to the matched line excerpt.
        prefix: &'static str,
        /// Maximum evidence characters copied from the matched line.
        max_chars: usize,
    },
    /// Run a dedicated pure pane classifier returning the raw offending line.
    Classifier {
        /// Classifier returning the raw offending line if startup is refused.
        detect: fn(&str) -> Option<String>,
        /// Error prefix prepended to the detected line.
        prefix: &'static str,
    },
}

/// Declarative screen, dialog, masking, and hard-block specification (`#113` D1).
#[derive(Debug, Clone, Copy)]
pub struct ScreenSpec {
    /// Tail pane state classifier.
    pub read_screen: fn(&str) -> ScreenReading,
    /// Optional startup trust dialog rule answered before the first prompt.
    pub startup_dialog: Option<StartupDialogRule>,
    /// Optional pane sanitizer applied before external excerpts leave the host.
    pub excerpt_mask: Option<fn(&str) -> String>,
    /// Startup refusal rule checked while waiting for the initial prompt.
    pub start_refusal: StartRefusalRule,
    /// Declarative run-time dialog resolution rows for this engine.
    pub dialog_rules: &'static [DialogRule],
    /// Engine-specific hard-block tail rules, checked on top of [`HARD_BLOCK_RULES`].
    pub hard_block_rules: &'static [HardBlockRule],
}

impl ScreenSpec {
    /// Classify the tail of `pane`.
    pub fn read_screen(&self, pane: &str) -> ScreenReading {
        (self.read_screen)(pane)
    }

    /// Keys answering a startup dialog on `pane`, if configured and shown.
    pub fn startup_answer(&self, pane: &str) -> Option<&'static [&'static str]> {
        self.startup_dialog.and_then(|rule| (rule.answer)(pane))
    }

    /// Pane masked per this engine's fail-closed excerpt policy.
    pub fn excerpt_source(&self, pane: &str) -> String {
        match self.excerpt_mask {
            Some(mask) => mask(pane),
            None => pane.to_string(),
        }
    }

    /// Fatal startup refusal reason for `pane`, if any.
    pub fn start_refusal(&self, pane: &str) -> Option<String> {
        match self.start_refusal {
            StartRefusalRule::None => None,
            StartRefusalRule::TailNeedles {
                needles,
                prefix,
                max_chars,
            } => {
                let masked = self.excerpt_source(pane);
                tail_lines(&masked, |_| true)
                    .into_iter()
                    .find(|line| {
                        let lower = line.to_lowercase();
                        needles.iter().any(|needle| lower.contains(needle))
                    })
                    .map(|line| {
                        let trimmed: String = line.trim().chars().take(max_chars).collect();
                        format!("{prefix}: {trimmed}")
                    })
            }
            StartRefusalRule::Classifier { detect, prefix } => {
                detect(pane).map(|line| format!("{prefix}: {line}"))
            }
        }
    }

    /// Resolve a run-time `dialog` using this spec's declarative table.
    pub fn dialog_answer(
        &self,
        engine: &str,
        dialog: &Dialog<'_>,
        workspace: &WorkspaceId,
    ) -> Answer {
        eval_dialog_rules(self.dialog_rules, engine, dialog, workspace)
    }

    /// Check hard-block tail rules or exit-only dialog choices.
    pub fn hard_block(&self, pane: &str, choices: &[String]) -> Option<&'static str> {
        eval_hard_block_rules(self.hard_block_rules, pane, choices)
    }
}

/// Static declarative specification of one [`AgentDriver`] (`#113` D1).
#[derive(Debug, Clone, Copy)]
pub struct DriverSpec {
    /// Wire identifier carried in events and commands.
    pub id: &'static str,
    /// Human-readable title.
    pub title: &'static str,
    /// Capability traits read by the Bridge and API.
    pub traits: DriverTraits,
    /// `major.minor` releases verified against Spawn's parser and screen rules.
    pub tested_versions: &'static [&'static str],
    /// Declarative screen, dialog, masking, and hard-block specification.
    pub screen: ScreenSpec,
}

/// Hook 3: native session ID binding and transcript/scan discovery (`#91` / `#113` D1).
#[derive(Debug, Clone, Copy)]
pub enum NativeSessionHook {
    /// The Bridge generates and passes the native session ID before launch.
    Assigned {
        /// Generate the native session ID for `execution`.
        new_session_id: fn(&ExecutionId) -> String,
        /// Resolve the transcript path for `(home, workspace, worker_id, native)`.
        transcript_path: fn(&EngineHome, &WorkspaceId, Option<&str>, &str) -> String,
    },
    /// The engine chooses its native session ID; Spawn discovers it from output or disk.
    Reported {
        /// Resolve the transcript path for `(home, workspace, worker_id, native)`.
        transcript_path: fn(&EngineHome, &WorkspaceId, Option<&str>, &str) -> String,
        /// Extract a reported native session ID from an output or JSONL line.
        reported_session: fn(&str) -> Option<String>,
        /// Resolve the conversation scan directory for `(home, worker_id)`.
        scan_dir: fn(&EngineHome, Option<&str>) -> Option<String>,
    },
}

impl NativeSessionHook {
    /// Binding mode implied by this hook variant.
    pub const fn binding(&self) -> SessionBinding {
        match self {
            Self::Assigned { .. } => SessionBinding::Assigned,
            Self::Reported { .. } => SessionBinding::Reported,
        }
    }

    /// Assigned native session ID for `execution`, or `None` when [`Self::Reported`].
    pub fn new_session_id(&self, execution: &ExecutionId) -> Option<String> {
        match self {
            Self::Assigned { new_session_id, .. } => Some(new_session_id(execution)),
            Self::Reported { .. } => None,
        }
    }

    /// Resolve transcript path for `(home, workspace, worker_id, native)`.
    pub fn transcript_path_for(
        &self,
        home: &EngineHome,
        workspace: &WorkspaceId,
        worker_id: Option<&str>,
        native: &str,
    ) -> String {
        match self {
            Self::Assigned {
                transcript_path, ..
            }
            | Self::Reported {
                transcript_path, ..
            } => transcript_path(home, workspace, worker_id, native),
        }
    }

    /// Extract a reported native session ID from `line`, or `None` when [`Self::Assigned`].
    pub fn reported_session(&self, line: &str) -> Option<String> {
        match self {
            Self::Assigned { .. } => None,
            Self::Reported {
                reported_session, ..
            } => reported_session(line),
        }
    }

    /// Conversation scan directory for `(home, worker_id)`, or `None` when [`Self::Assigned`].
    pub fn session_scan_dir_for(
        &self,
        home: &EngineHome,
        worker_id: Option<&str>,
    ) -> Option<String> {
        match self {
            Self::Assigned { .. } => None,
            Self::Reported { scan_dir, .. } => scan_dir(home, worker_id),
        }
    }
}

/// One engine, as the Bridge sees it (`#91` / `#113` D1 3-hook seam).
pub trait AgentDriver: Send + Sync + std::fmt::Debug {
    /// Static metadata and declarative screen/dialog/hard-block spec.
    fn spec(&self) -> &'static DriverSpec;

    /// Wire name, as `execution.started` and commands carry it.
    fn id(&self) -> &'static str {
        self.spec().id
    }

    /// Hook 1: how to start the engine from `home` for `launch`.
    fn launch(&self, home: &EngineHome, launch: &EngineLaunch<'_>) -> LaunchPlan;

    /// Hook 2: what one transcript line says.
    fn read_line(&self, line: &str, cursor: &mut LineCursor) -> LineFacts;

    /// Hook 3: how native sessions are bound and located on disk.
    fn session_binding(&self) -> NativeSessionHook;
}

impl dyn AgentDriver + '_ {
    /// Human-readable engine title.
    pub fn title(&self) -> &'static str {
        self.spec().title
    }

    /// Engine capability traits.
    pub fn traits(&self) -> DriverTraits {
        self.spec().traits
    }

    /// Verified `major.minor` releases for this engine.
    pub fn tested_versions(&self) -> &'static [&'static str] {
        self.spec().tested_versions
    }

    /// Native session ID pre-assigned for `execution`, if [`SessionBinding::Assigned`].
    pub fn new_session_id(&self, execution: &ExecutionId) -> Option<String> {
        self.session_binding().new_session_id(execution)
    }

    /// Transcript path for `native` in `workspace`.
    pub fn transcript_path(
        &self,
        home: &EngineHome,
        workspace: &WorkspaceId,
        native: &str,
    ) -> String {
        self.transcript_path_for(home, workspace, None, native)
    }

    /// Transcript path for `native` and `worker_id` in `workspace`.
    pub fn transcript_path_for(
        &self,
        home: &EngineHome,
        workspace: &WorkspaceId,
        worker_id: Option<&str>,
        native: &str,
    ) -> String {
        self.session_binding()
            .transcript_path_for(home, workspace, worker_id, native)
    }

    /// Native session ID reported by `line`, if [`SessionBinding::Reported`].
    pub fn reported_session(&self, line: &str) -> Option<String> {
        self.session_binding().reported_session(line)
    }

    /// Base conversation scan directory below `home`, if supported.
    pub fn session_scan_dir(&self, home: &EngineHome) -> Option<String> {
        self.session_scan_dir_for(home, None)
    }

    /// Conversation scan directory for `worker_id`, falling back to `home`.
    pub fn session_scan_dir_for(
        &self,
        home: &EngineHome,
        worker_id: Option<&str>,
    ) -> Option<String> {
        self.session_binding().session_scan_dir_for(home, worker_id)
    }

    /// Classify the tail of `pane`.
    pub fn read_screen(&self, pane: &str) -> ScreenReading {
        self.spec().screen.read_screen(pane)
    }

    /// Keys that answer a startup trust dialog shown on `pane`, if any.
    pub fn startup_answer(&self, pane: &str) -> Option<&'static [&'static str]> {
        self.spec().screen.startup_answer(pane)
    }

    /// Pane masked per this driver's fail-closed excerpt policy.
    pub fn excerpt_source(&self, pane: &str) -> String {
        self.spec().screen.excerpt_source(pane)
    }

    /// Fatal startup refusal reason for `pane`, if any.
    pub fn start_refusal(&self, pane: &str) -> Option<String> {
        self.spec().screen.start_refusal(pane)
    }

    /// Resolve a run-time `dialog` via this driver's declarative table.
    pub fn dialog_answer(&self, dialog: &Dialog<'_>, workspace: &WorkspaceId) -> Answer {
        self.spec()
            .screen
            .dialog_answer(self.id(), dialog, workspace)
    }

    /// Declarative dialog resolution table entries for this engine.
    pub fn dialog_rules(&self) -> &'static [DialogRule] {
        self.spec().screen.dialog_rules
    }

    /// Engine-specific hard-block tail rules, checked on top of [`HARD_BLOCK_RULES`].
    pub fn hard_block_rules(&self) -> &'static [HardBlockRule] {
        self.spec().screen.hard_block_rules
    }

    /// Check this engine's hard-block tail rules or exit-only dialog choices.
    pub fn hard_block(&self, pane: &str, choices: &[String]) -> Option<&'static str> {
        self.spec().screen.hard_block(pane, choices)
    }
}

/// Parse a dotted semantic version (`1.5.17`, `0.171.0`) from CLI `--version` output.
#[must_use]
pub fn parse_cli_version(answer: &str) -> Option<String> {
    answer
        .split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| {
            word.contains('.')
                && word
                    .split('.')
                    .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_string)
}

/// Whether `version`'s `major.minor` matches one of `tested`.
#[must_use]
pub fn version_matches_tested(version: &str, tested: &[&str]) -> bool {
    let mut parts = version.split('.');
    let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
        return false;
    };
    tested.contains(&format!("{major}.{minor}").as_str())
}

/// How a [`DialogRule`] matches `Dialog::rule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleMatch {
    /// Matches any `dialog.rule` (`Some(_)` or `None`).
    Any,
    /// Matches only `dialog.rule == None`.
    None,
    /// Matches `dialog.rule == Some(id)`.
    Exact(&'static str),
}

/// Guard checked after matching a [`DialogRule`]'s engine/rule/kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogGuard {
    /// Always applies once matched.
    Always,
    /// Applies only when `dialog.body` shows the workspace folder and
    WorkspaceTrustedFolder {
        /// Human escalation reason returned when folder/cursor checks fail.
        mismatch_reason: &'static str,
    },
}

/// Outcome returned when a [`DialogRule`] passes its guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogOutcome {
    /// Press these keys (terminal key names), in order, once.
    Keys(&'static [&'static str]),
    /// Escalate to a human with this reason.
    Escalate(&'static str),
}

/// Declarative screen/dialog resolution rule (`#113` D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogRule {
    /// Engine identifier (`"agy"`, `"claude"`, `"codex"`, `"opencode"`).
    pub engine: &'static str,
    /// How `dialog.rule` is matched against the host manifest rule id.
    pub rule: RuleMatch,
    /// Optional prompt kind filter (`Some("trust")`, `Some("permission")`, etc.).
    pub kind: Option<&'static str>,
    /// Precondition guard evaluated after matching `engine`, `rule`, and `kind`.
    pub guard: DialogGuard,
    /// Resolution outcome applied when the guard succeeds.
    pub outcome: DialogOutcome,
}

impl DialogRule {
    pub(crate) const fn escalate(
        engine: &'static str,
        rule: RuleMatch,
        kind: Option<&'static str>,
        reason: &'static str,
    ) -> Self {
        Self {
            engine,
            rule,
            kind,
            guard: DialogGuard::Always,
            outcome: DialogOutcome::Escalate(reason),
        }
    }

    pub(crate) const fn uncaptured(
        engine: &'static str,
        rule: RuleMatch,
        kind: Option<&'static str>,
    ) -> Self {
        Self::escalate(engine, rule, kind, UNCAPTURED)
    }
}

/// Declarative hard-block tail text rule (`#113` D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardBlockRule {
    /// Lowercased substring matched against the trailing pane lines.
    pub needle: &'static str,
    /// Short human-facing reason reported when `needle` matches.
    pub reason: &'static str,
}

impl HardBlockRule {
    pub(crate) const fn new(needle: &'static str, reason: &'static str) -> Self {
        Self { needle, reason }
    }
}

/// A dialog the run-time resolver found on a pane (design section 6.3),
#[derive(Debug, Clone, Copy)]
pub struct Dialog<'a> {
    /// The host's rule that read it blocked (Herdr's manifest rule id.
    pub rule: Option<&'a str>,
    /// Spawn's prompt kind (`permission`, `choice`, `yes_no`, `confirm`),
    pub kind: &'a str,
    /// The label of the choice the dialog's cursor stands on, if drawn.
    pub cursor: Option<&'a str>,
    /// The labels of its choices, in order.
    pub choices: &'a [String],
    /// What the dialog asks to approve, one entry a line (its body), and
    pub body: &'a [String],
}

/// What the resolver does with a dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Press these keys (tmux names), in order, once.
    Keys(&'static [&'static str]),
    /// Press nothing: a person decides. The reason is said.
    Escalate(&'static str),
}

pub(crate) const UNCAPTURED: &str = "no captured screen of this dialog yet: a person answers it";
pub(crate) const MAX_ERROR_CHARS: usize = 2000;
pub(crate) const MAX_EVIDENCE_CHARS: usize = 200;
const MIN_PLAIN_SESSION_LEN: usize = 8;

/// The resolver's table (design section 6.3), pure. A row whose dialog
pub const CLAUDE_DIALOG_RULES: &[DialogRule] = &[
    DialogRule::escalate(
        "claude",
        RuleMatch::Any,
        Some("trust"),
        "Claude Code's trust dialog is the Bridge's startup answer: a person answers it later",
    ),
    DialogRule::uncaptured("claude", RuleMatch::None, Some("permission")),
    DialogRule::uncaptured(
        "claude",
        RuleMatch::Exact("bash_permission_prompt"),
        Some("permission"),
    ),
    DialogRule::uncaptured(
        "claude",
        RuleMatch::Exact("generic_permission_prompt"),
        Some("permission"),
    ),
    DialogRule::uncaptured("claude", RuleMatch::Exact("live_blocked_form"), None),
    DialogRule::uncaptured("claude", RuleMatch::Exact("mcp_elicitation_prompt"), None),
    DialogRule::uncaptured("claude", RuleMatch::Exact("dynamic_workflow_prompt"), None),
];

/// Declarative dialog rules for Antigravity CLI (`#113` D1).
pub const AGY_DIALOG_RULES: &[DialogRule] = &[
    DialogRule {
        engine: "agy",
        rule: RuleMatch::Exact("trust_prompt"),
        kind: None,
        guard: DialogGuard::WorkspaceTrustedFolder {
            mismatch_reason: "agy's trust dialog names another folder, or its cursor is not on trust",
        },
        outcome: DialogOutcome::Keys(&crate::screen::AGY_TRUST_KEYS),
    },
    DialogRule::uncaptured("agy", RuleMatch::Exact("permission_prompt"), None),
    DialogRule::uncaptured("agy", RuleMatch::Exact("question_prompt"), None),
];

/// Declarative resolver rules across all engines (`#113` D1; design section 6.3).
pub const DIALOG_RULES: &[DialogRule] = &[
    AGY_DIALOG_RULES[0],
    CLAUDE_DIALOG_RULES[0],
    CLAUDE_DIALOG_RULES[1],
    CLAUDE_DIALOG_RULES[2],
    CLAUDE_DIALOG_RULES[3],
    AGY_DIALOG_RULES[1],
    AGY_DIALOG_RULES[2],
    CLAUDE_DIALOG_RULES[4],
    CLAUDE_DIALOG_RULES[5],
    CLAUDE_DIALOG_RULES[6],
    CODEX_DIALOG_RULES[0],
    CODEX_DIALOG_RULES[1],
    CODEX_DIALOG_RULES[2],
    CODEX_DIALOG_RULES[3],
    CODEX_DIALOG_RULES[4],
    DialogRule::uncaptured("opencode", RuleMatch::Exact("permission_required"), None),
    GEMINI_DIALOG_RULES[0],
    GEMINI_DIALOG_RULES[1],
    GEMINI_DIALOG_RULES[2],
    GEMINI_DIALOG_RULES[3],
];

/// Evaluate a slice of declarative [`DialogRule`] rows for `(engine, dialog, workspace)`.
pub fn eval_dialog_rules(
    rules: &[DialogRule],
    engine: &str,
    dialog: &Dialog<'_>,
    workspace: &WorkspaceId,
) -> Answer {
    for row in rules {
        if row.engine != engine {
            continue;
        }
        let rule_matches = match row.rule {
            RuleMatch::Any => true,
            RuleMatch::None => dialog.rule.is_none(),
            RuleMatch::Exact(id) => dialog.rule == Some(id),
        };
        if !rule_matches || row.kind.is_some_and(|kind| dialog.kind != kind) {
            continue;
        }
        match row.guard {
            DialogGuard::Always => {}
            DialogGuard::WorkspaceTrustedFolder { mismatch_reason } => {
                let folder = workspace.path().trim_end_matches('/');
                let shown = dialog
                    .body
                    .iter()
                    .any(|line| line.trim().trim_end_matches('/') == folder);
                let trusting = dialog
                    .cursor
                    .is_some_and(|cursor| cursor.trim() == "Yes, I trust this folder");
                if !shown || !trusting {
                    return Answer::Escalate(mismatch_reason);
                }
            }
        }
        return match row.outcome {
            DialogOutcome::Keys(keys) => Answer::Keys(keys),
            DialogOutcome::Escalate(reason) => Answer::Escalate(reason),
        };
    }
    Answer::Escalate("no row of the resolver's table covers this dialog")
}

/// Look up `(engine, dialog)` via the registered driver's [`ScreenSpec`], else [`DIALOG_RULES`].
pub fn table_answer(engine: &str, dialog: &Dialog<'_>, workspace: &WorkspaceId) -> Answer {
    match driver(engine) {
        Some(driver) => driver
            .spec()
            .screen
            .dialog_answer(engine, dialog, workspace),
        None => eval_dialog_rules(DIALOG_RULES, engine, dialog, workspace),
    }
}

/// Screens no key may answer, for every engine, ordered by reason precedence.
pub const HARD_BLOCK_RULES: &[HardBlockRule] = &[
    HardBlockRule::new("please run /login", "login required"),
    HardBlockRule::new("login required", "login required"),
    HardBlockRule::new("not logged in", "login required"),
    HardBlockRule::new("oauth token has expired", "login expired"),
    HardBlockRule::new("authentication_error", "login expired"),
    HardBlockRule::new("rate limit reached", "rate limit"),
    HardBlockRule::new("rate_limit_error", "rate limit"),
    HardBlockRule::new("usage limit reached", "quota reached"),
    HardBlockRule::new("quota exceeded", "quota reached"),
    HardBlockRule::new("resource_exhausted", "quota reached"),
    HardBlockRule::new("update required", "update required"),
    HardBlockRule::new("please update to continue", "update required"),
];

/// Evaluate [`HARD_BLOCK_RULES`] plus engine `rules` (or exit-only dialog choices) on
/// `pane`; the earliest reason in [`HARD_BLOCK_RULES`] order wins.
pub fn eval_hard_block_rules(
    rules: &[HardBlockRule],
    pane: &str,
    choices: &[String],
) -> Option<&'static str> {
    let lines: Vec<&str> = pane.lines().collect();
    let tail = lines[lines.len().saturating_sub(crate::screen::TAIL_LINES)..]
        .join("\n")
        .to_lowercase();
    let rank = |reason: &str| {
        HARD_BLOCK_RULES
            .iter()
            .position(|rule| rule.reason == reason)
    };
    if let Some(rule) = HARD_BLOCK_RULES
        .iter()
        .chain(rules)
        .filter(|rule| tail.contains(rule.needle))
        .min_by_key(|rule| rank(rule.reason).unwrap_or(usize::MAX))
    {
        return Some(rule.reason);
    }
    let exits = |label: &String| {
        let lower = label.to_lowercase();
        ["exit", "quit"].iter().any(|word| {
            lower
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == *word)
        })
    };
    (!choices.is_empty() && choices.iter().all(exits)).then_some("only exit choices")
}

/// Why the pane's tail is a hard block, if it is one: a login required or
pub fn hard_block(pane: &str, choices: &[String]) -> Option<&'static str> {
    eval_hard_block_rules(&[], pane, choices)
}

/// Evaluate hard-block rules using `engine`'s [`ScreenSpec`] when registered,
#[must_use]
pub fn hard_block_for(
    engine: Option<&str>,
    pane: &str,
    choices: &[String],
) -> Option<&'static str> {
    match engine.and_then(driver) {
        Some(driver) => driver.spec().screen.hard_block(pane, choices),
        None => hard_block(pane, choices),
    }
}

fn claude_transcript_for(
    home: &EngineHome,
    workspace: &WorkspaceId,
    _worker_id: Option<&str>,
    native: &str,
) -> String {
    claude_transcript_path(&home.sessions, workspace, native)
}

/// Declarative specification for [`ClaudeDriver`].
pub const CLAUDE_SPEC: DriverSpec = DriverSpec {
    id: crate::event::ENGINE,
    title: "Claude Code",
    traits: DriverTraits {
        session: SessionBinding::Assigned,
        turns: TurnSource::Transcript,
        guard: Guard::Settings,
    },
    tested_versions: &[],
    screen: ScreenSpec {
        read_screen: read_claude_screen,
        startup_dialog: Some(StartupDialogRule {
            answer: claude_trust_answer,
        }),
        excerpt_mask: Some(drop_claude_passive_toasts),
        start_refusal: StartRefusalRule::None,
        dialog_rules: CLAUDE_DIALOG_RULES,
        hard_block_rules: &[],
    },
};

/// Claude Code, interactive in a terminal: everything it does is the
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeDriver;

impl AgentDriver for ClaudeDriver {
    fn spec(&self) -> &'static DriverSpec {
        &CLAUDE_SPEC
    }

    fn launch(&self, home: &EngineHome, launch: &EngineLaunch<'_>) -> LaunchPlan {
        let settings = claude_settings_with_model(
            launch.relay,
            launch.profile,
            launch.config_dir,
            launch.model,
        );
        LaunchPlan {
            program: home.program.clone(),
            arguments: claude_arguments(launch.session, &settings),
            environment: Vec::new(),
            settings,
        }
    }

    fn read_line(&self, line: &str, cursor: &mut LineCursor) -> LineFacts {
        cursor.lines = cursor.lines.saturating_add(1);
        let mut events = claude_line(line);
        if let Some(usage) = claude_usage(line) {
            events.insert(0, usage);
        }
        LineFacts {
            events,
            version: claude_version(line),
        }
    }

    fn session_binding(&self) -> NativeSessionHook {
        NativeSessionHook::Assigned {
            new_session_id: claude_session_id,
            transcript_path: claude_transcript_for,
        }
    }
}

/// agy's default home, below the user's: `~/.gemini/antigravity-cli`
pub const AGY_HOME: &str = ".gemini/antigravity-cli";

/// The Antigravity CLI (`agy`), interactive in a terminal, on a host that
#[derive(Debug, Clone, Copy, Default)]
pub struct AgyDriver;

/// agy's launch arguments: always the model (agy falls back silently to
pub fn agy_arguments(model: &str, cwd: &str, resume: Option<&str>) -> Vec<String> {
    let settings = serde_json::json!({
        "trustedWorkspaces": [cwd],
        "toolPermission": "always-proceed",
        "showFeedbackSurvey": false,
    })
    .to_string();
    let mut arguments = Vec::new();
    if let Some(conversation) = resume {
        arguments.extend(["--conversation".to_string(), conversation.to_string()]);
    }
    arguments.extend([
        "--model".to_string(),
        model.to_string(),
        "--dangerously-skip-permissions".to_string(),
        "--settings".to_string(),
        settings,
    ]);
    arguments
}

/// Whether `native` may name an agy conversation in a path: a plain id
pub fn plain_session_id(native: &str) -> bool {
    !native.is_empty()
        && native.len() <= 128
        && native
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn agy_brain_dir(home: &EngineHome, worker_id: Option<&str>) -> String {
    if let Some(worker_id) = worker_id
        && let Some(worker_brain) = home.worker_brain_dir(worker_id)
    {
        return worker_brain.display().to_string();
    }
    if let Some(shared) = home.shared_brain_dir() {
        return shared.display().to_string();
    }
    format!("{}/brain", home.sessions.trim_end_matches('/'))
}

#[allow(clippy::unnecessary_wraps)]
fn agy_scan_dir_for(home: &EngineHome, worker_id: Option<&str>) -> Option<String> {
    Some(agy_brain_dir(home, worker_id))
}

fn agy_transcript_for(
    home: &EngineHome,
    _workspace: &WorkspaceId,
    worker_id: Option<&str>,
    native: &str,
) -> String {
    let brain = agy_brain_dir(home, worker_id);
    format!(
        "{}/{native}/.system_generated/logs/transcript_full.jsonl",
        brain.trim_end_matches('/')
    )
}

fn agy_reported_session(_line: &str) -> Option<String> {
    None
}

fn agy_trust_answer(pane: &str) -> Option<&'static [&'static str]> {
    is_agy_trust_dialog(pane).then_some(&AGY_TRUST_KEYS[..])
}

/// Declarative specification for [`AgyDriver`].
pub const AGY_SPEC: DriverSpec = DriverSpec {
    id: "agy",
    title: "Antigravity CLI",
    traits: DriverTraits {
        session: SessionBinding::Reported,
        turns: TurnSource::Transcript,
        guard: Guard::Sandbox,
    },
    tested_versions: &AGY_TESTED,
    screen: ScreenSpec {
        read_screen: read_agy_screen,
        startup_dialog: Some(StartupDialogRule {
            answer: agy_trust_answer,
        }),
        excerpt_mask: Some(drop_agy_account_lines),
        start_refusal: StartRefusalRule::Classifier {
            detect: agy_unknown_model,
            prefix: "agy does not know the model it was started on, and would run its own",
        },
        dialog_rules: AGY_DIALOG_RULES,
        hard_block_rules: &[],
    },
};

impl AgentDriver for AgyDriver {
    fn spec(&self) -> &'static DriverSpec {
        &AGY_SPEC
    }

    fn launch(&self, home: &EngineHome, launch: &EngineLaunch<'_>) -> LaunchPlan {
        let arguments = agy_arguments(
            launch.model.or(home.model.as_deref()).unwrap_or_default(),
            launch.cwd.unwrap_or_default(),
            launch.session.resumed(),
        );
        let settings = arguments.last().cloned().unwrap_or_default();
        LaunchPlan {
            program: home.program.clone(),
            arguments,
            environment: Vec::new(),
            settings,
        }
    }

    fn read_line(&self, line: &str, cursor: &mut LineCursor) -> LineFacts {
        cursor.lines = cursor.lines.saturating_add(1);
        LineFacts {
            events: agy_line(line, cursor),
            version: None,
        }
    }

    fn session_binding(&self) -> NativeSessionHook {
        NativeSessionHook::Reported {
            transcript_path: agy_transcript_for,
            reported_session: agy_reported_session,
            scan_dir: agy_scan_dir_for,
        }
    }
}

/// The `major.minor` versions of agy Spawn's readings were checked against
pub const AGY_TESTED: [&str; 1] = ["1.5"];

impl AgyDriver {
    /// The model labels an `agy models` listing names, sorted, once each.
    pub fn known_models(listing: &str) -> Vec<String> {
        let mut known = std::collections::BTreeSet::new();
        for line in listing.lines() {
            let line = crate::screen::strip_ansi(line);
            let line = line
                .trim()
                .trim_start_matches(['-', '*', '•', '>', '│', '|'])
                .trim();
            let Some(first) = line.split_whitespace().next() else {
                continue;
            };
            let word = first.trim_end_matches([':', ',', '*']);
            let lower = line.to_lowercase();
            if lower.starts_with("error")
                || lower.starts_with("fetching")
                || lower.starts_with("available")
                || lower.starts_with("usage")
            {
                continue;
            }
            if crate::command::is_model_label(word)
                && word.chars().any(|c| c.is_ascii_digit() || c == '-')
                && word.chars().any(|c| c.is_ascii_alphabetic())
            {
                known.insert(word.to_string());
            }
        }
        known.into_iter().collect()
    }

    /// The version an `agy --version` answer names (`1.5.17`): its first
    pub fn version(answer: &str) -> Option<String> {
        parse_cli_version(answer)
    }

    /// Whether `version`'s `major.minor` is one Spawn was checked against
    pub fn version_tested(version: &str) -> bool {
        version_matches_tested(version, &AGY_TESTED)
    }
}

/// The pane as an excerpt that leaves the host may quote it, for an
pub fn excerpt_for(engine: Option<&str>, pane: &str) -> String {
    match engine.and_then(driver) {
        Some(driver) => driver.spec().screen.excerpt_source(pane),
        None => drop_agy_account_lines(pane),
    }
}

pub use crate::driver_codex::{
    CODEX_DIALOG_RULES, CODEX_ENV_ALLOWLIST, CODEX_HARD_BLOCK_RULES, CODEX_HOME, CODEX_ID,
    CODEX_SPEC, CODEX_TESTED, CodexDriver, codex_arguments, codex_line, read_codex_screen,
};

pub use crate::driver_gemini::{
    GEMINI_DIALOG_RULES, GEMINI_ENV_ALLOWLIST, GEMINI_HARD_BLOCK_RULES, GEMINI_HOME, GEMINI_ID,
    GEMINI_SPEC, GEMINI_TESTED, GEMINI_TITLE, GeminiDriver, filter_gemini_env, gemini_arguments,
    gemini_line, is_gemini_chat_filename, is_gemini_trust_dialog, is_safe_gemini_model,
    is_safe_gemini_session_id, read_gemini_screen,
};

static CLAUDE: ClaudeDriver = ClaudeDriver;

static AGY: AgyDriver = AgyDriver;

static CODEX: CodexDriver = CodexDriver;

static GEMINI: GeminiDriver = GeminiDriver;

static DRIVERS: [&dyn AgentDriver; 4] = [&CLAUDE, &AGY, &CODEX, &GEMINI];

/// Every registered driver.
pub fn drivers() -> &'static [&'static dyn AgentDriver] {
    &DRIVERS
}

/// The driver registered as `id`.
pub fn driver(id: &str) -> Option<&'static dyn AgentDriver> {
    drivers().iter().copied().find(|driver| driver.id() == id)
}

/// The driver registered as `id`, else [`DEFAULT`]'s: a logged record that
pub fn driver_or_default(id: &str) -> &'static dyn AgentDriver {
    driver(id).unwrap_or(&CLAUDE)
}

/// Whether `native` is safe to embed in paths and CLI resume arguments.
#[must_use]
pub fn is_safe_driver_session_id(native: &str) -> bool {
    plain_session_id(native) && !native.starts_with('-') && !native.starts_with('.')
}

/// Whether `model` is a safe model identifier for an engine's `--model`.
#[must_use]
pub fn is_safe_driver_model(model: &str) -> bool {
    crate::command::is_model_label(model.trim())
}

/// The first string under `keys` in `val`, if non-empty.
pub(crate) fn json_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| val.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

pub(crate) fn filter_env_allowlist(
    pairs: &[(&str, &str)],
    allowlist: &[&str],
) -> Vec<(String, String)> {
    let mut allowed: Vec<(String, String)> = Vec::new();
    for &(key, value) in pairs {
        let clean = value.trim();
        if !allowlist.contains(&key) || clean.is_empty() || clean.contains(['\0', '\r', '\n']) {
            continue;
        }
        if let Some(existing) = allowed.iter_mut().find(|(k, _)| k == key) {
            existing.1 = clean.to_string();
        } else {
            allowed.push((key.to_string(), clean.to_string()));
        }
    }
    allowed
}

pub(crate) fn driver_transcript_path(home: &EngineHome, subdir: &str, native: &str) -> String {
    let safe = if is_safe_driver_session_id(native) {
        native.to_string()
    } else {
        let cleaned: String = sanitize_worker_key(native)
            .chars()
            .map(|c| if c == '.' { '_' } else { c })
            .collect();
        if cleaned.is_empty() {
            "invalid".to_string()
        } else {
            cleaned
        }
    };
    let base = home.sessions.trim().trim_end_matches('/');
    format!("{base}/{subdir}/{safe}.jsonl")
}

pub(crate) fn driver_scan_dir(home: &EngineHome, subdir: &str) -> Option<String> {
    let base = home.sessions.trim().trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}/{subdir}"))
}

pub(crate) fn reported_plain_session(line: &str, needles: &[&str]) -> Option<String> {
    let plain = strip_ansi(line);
    let lower = plain.to_ascii_lowercase();
    for needle in needles {
        if let Some(at) = lower.find(needle)
            && let Some(token) = plain[at + needle.len()..].split_whitespace().next()
        {
            let id = token.trim_end_matches([',', '.', ';', ')', ']', '"', '\'']);
            if is_safe_driver_session_id(id)
                && id.len() >= MIN_PLAIN_SESSION_LEN
                && (id.contains('-') || id.bytes().any(|b| b.is_ascii_digit()))
            {
                return Some(id.to_string());
            }
        }
    }
    None
}

pub(crate) fn keyed(kind: EventKind, source_event_id: String) -> Normalized {
    Normalized {
        kind,
        source_event_id: Some(source_event_id),
    }
}

pub(crate) fn clean_error(raw: &str) -> String {
    redact(raw).chars().take(MAX_ERROR_CHARS).collect()
}

pub(crate) fn screen_reading(state: ScreenState, evidence: &str) -> ScreenReading {
    ScreenReading {
        state,
        evidence: evidence.trim().chars().take(MAX_EVIDENCE_CHARS).collect(),
    }
}

pub(crate) fn push_user_message_events(text: &str, line_key: &str, events: &mut Vec<Normalized>) {
    events.push(keyed(
        EventKind::MessageReceived {},
        format!("{line_key}:received"),
    ));
    for command_id in markers(text) {
        events.push(keyed(
            EventKind::MessageTaken { command_id },
            format!("{line_key}:taken:{}", command_id.0),
        ));
    }
}

pub(crate) fn push_model_usage(
    events: &mut Vec<Normalized>,
    msg_id: String,
    model: &str,
    at_ms: i64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
) {
    if (input_tokens, output_tokens, cache_read_tokens) == (0, 0, 0) {
        return;
    }
    events.push(keyed(
        EventKind::ModelUsage {
            message_id: msg_id.clone(),
            model: model.to_string(),
            at_ms,
            input_tokens,
            output_tokens,
            cache_write_tokens: 0,
            cache_read_tokens,
        },
        msg_id,
    ));
}

pub(crate) fn push_tool_started(
    events: &mut Vec<Normalized>,
    tool_name: &str,
    id: &str,
    input: Option<&Value>,
) {
    events.push(keyed(
        EventKind::ToolStarted {
            summary: tool_summary(tool_name, input),
            tool_name: tool_name.to_string(),
            tool_use_id: id.to_string(),
            summary_whole: false,
        },
        format!("{id}:started"),
    ));
}

pub(crate) fn tool_end_event(
    id: &str,
    failed: Option<String>,
    duration_ms: Option<u64>,
    output_preview: Option<String>,
) -> Normalized {
    let kind = match failed {
        Some(error) => EventKind::ToolFailed {
            tool_use_id: id.to_string(),
            error,
        },
        None => EventKind::ToolCompleted {
            tool_use_id: id.to_string(),
            duration_ms,
            output_preview,
        },
    };
    keyed(kind, format!("{id}:ended"))
}

pub(crate) fn mask_pane_lines(pane: &str, secret: fn(&str) -> bool) -> String {
    let no_account = drop_agy_account_lines(pane);
    let mut kept = String::with_capacity(no_account.len());
    for line in no_account.lines() {
        if !secret(&strip_ansi(line)) {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

pub(crate) fn has_key_assignment(lower: &str, needle: &str) -> bool {
    let mut rest = lower;
    while let Some(at) = rest.find(needle) {
        let after = rest[at + needle.len()..].trim_start_matches([' ', '\t']);
        if after.starts_with('=') || after.starts_with(':') {
            return true;
        }
        rest = &rest[at + needle.len()..];
    }
    false
}

pub(crate) fn has_prefixed_token(bytes: &[u8], prefix: &[u8], min_rest: usize) -> bool {
    bytes.windows(prefix.len()).enumerate().any(|(idx, w)| {
        w == prefix
            && (idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric())
            && bytes[idx + prefix.len()..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                .count()
                >= min_rest
    })
}

pub(crate) fn has_braille_spinner(trimmed: &str) -> bool {
    trimmed
        .chars()
        .next()
        .is_some_and(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
}

pub(crate) struct TailScreenDetector {
    pub secret: fn(&str) -> bool,
    pub permission: fn(&[String]) -> Option<&str>,
    pub trust: fn(&[String]) -> bool,
    pub busy: fn(&str) -> bool,
    pub error: fn(&str) -> bool,
    pub prompt: for<'a> fn(&'a [String]) -> Option<(usize, &'a str)>,
    pub idle_body: fn(&str) -> bool,
}

impl TailScreenDetector {
    pub(crate) fn read(&self, pane: &str) -> ScreenReading {
        let lines = tail_lines(pane, |line| !holds_email(line) && !(self.secret)(line));
        if lines.is_empty() {
            return ScreenReading::unknown();
        }
        if let Some(perm) = (self.permission)(&lines) {
            return screen_reading(ScreenState::Permission, perm);
        }
        if (self.trust)(&lines) {
            return ScreenReading::unknown();
        }
        if let Some(busy) = lines[lines.len().saturating_sub(4)..]
            .iter()
            .rev()
            .find(|line| (self.busy)(line))
        {
            return screen_reading(ScreenState::Busy, busy);
        }
        let Some((prompt_idx, body)) = (self.prompt)(&lines) else {
            return ScreenReading::unknown();
        };
        let activity = &lines[prompt_idx.saturating_sub(4)..prompt_idx];
        if let Some(line) = activity.iter().find(|line| (self.busy)(line)) {
            return screen_reading(ScreenState::Busy, line);
        }
        let idle = (self.idle_body)(body);
        if idle && let Some(line) = activity.iter().rev().find(|line| (self.error)(line)) {
            return screen_reading(ScreenState::Error, line);
        }
        let state = if idle {
            ScreenState::Ready
        } else {
            ScreenState::Drafted
        };
        screen_reading(state, &lines[prompt_idx])
    }
}

pub(crate) fn find_footer_prompt<'a>(
    lines: &'a [String],
    prefixes: &[char],
    footer_hints: &[&str],
    placeholder_ok: impl Fn(&str) -> bool,
) -> Option<(usize, &'a str)> {
    let has_footer_below = |idx: usize| {
        lines[idx + 1..].iter().any(|line| {
            let lower = line.to_lowercase();
            footer_hints.iter().any(|hint| lower.contains(hint))
        })
    };
    for (idx, line) in lines.iter().enumerate().rev() {
        let trimmed = line.trim();
        let Some(rest) = prefixes.iter().find_map(|&p| trimmed.strip_prefix(p)) else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let body = rest.trim();
        if placeholder_ok(body) || has_footer_below(idx) {
            return Some((idx, body));
        }
    }
    None
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
