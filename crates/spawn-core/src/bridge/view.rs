//! What the log says of one session ([`SessionView`]): its execution, its
//! native session, its model label and its checkpoint state.

use std::collections::{HashMap, HashSet};

use super::active::Active;
use super::steps_state::{Inputs, Press, Steps, Typing, TypingStep, after};
use crate::event::{
    CheckpointReason, CommandStep, EventKind, EventRecord, GlobalPosition, LaunchSummary,
    ModelProfile, NewEvent, Source,
};
use crate::id::{AgentId, CommandId, CommitId, ExecutionId};
use crate::screen::ScreenState;

/// What the Bridge knows about one session.
#[derive(Debug, Clone)]
pub(super) struct SessionView {
    pub(super) agent_id: AgentId,
    /// Commands accepted but not finished. An unfinished start keeps the
    /// mount its log records so a reclaimed command can use it.
    pub(super) unfinished: HashSet<CommandId>,
    /// The native session the latest execution ran, which a resume
    /// continues.
    pub(super) native: Option<String>,
    /// Every `Source::Claude` transcript event key (`source_event_id`) the
    /// log has folded for this session. After a restart the transcript is
    /// read again from offset 0; lines whose events are already in this set
    /// are not appended a second time and do not re-arm a turn checkpoint
    /// (incident 2026-12-06: a WAN restart replayed ~2,912 recorded events
    /// serially at one RTT each, starving the engine check for ~9 minutes).
    pub(super) seen_claude_events: HashSet<String>,
    /// Every native session an execution of this session was bound to: a
    /// fresh start never binds one of them again ([`Bridge::bind_reported`](super::state::Bridge::bind_reported)).
    pub(super) natives: HashSet<String>,
    /// The log holds events read from that session's transcript: it
    /// existed, and a resume must not start without it.
    pub(super) transcript_read: bool,
    /// The profile the session's last execution started with: what a start
    /// or resume that names none runs on.
    pub(super) model: ModelProfile,
    /// The engine the session's last execution started: what a resume
    /// runs.
    pub(super) engine: String,
    /// The model label an engine told its model at launch (agy) last
    /// started on, as its `execution.started` records it (the launch's
    /// `model`): what a resume runs, so a resumed worker stays on its
    /// preset's model. None for Claude Code, and for an execution that
    /// recorded none (the host's `SPAWN_AGY_MODEL` then).
    pub(super) model_label: Option<String>,
    pub(super) active: Option<Active>,
    /// What the log last says the agent's branch points at: the commit of
    /// its last `artifact.committed`, or the fork its branch was created at.
    /// The agent's branch is shared by its sessions: recovery takes the
    /// latest of these over all of them, by log position.
    pub(super) recorded_head: Option<(CommitId, GlobalPosition)>,
    /// The session's latest execution, where it started in the log, and
    /// whether it has ended.
    pub(super) latest: Option<(ExecutionId, GlobalPosition, bool)>,
    /// What the log says each command's handling already did
    /// ([`CommandStep`]): a retried command and a restarted Bridge go on from
    /// there instead of doing an effect twice.
    pub(super) steps: HashMap<CommandId, Steps>,
    /// The latest prompt the engine's transcript recorded: its execution and
    /// where it is in the log.
    pub(super) last_message: Option<(ExecutionId, GlobalPosition)>,
    /// What the log says about the session's inputs ([`Inputs`]).
    pub(super) inputs: Inputs,
    /// Where each unfinished command's `command.accepted` is in the log.
    pub(super) accepted_at: HashMap<CommandId, GlobalPosition>,
    /// Where the session's latest `pressed` or `typed` step is: what a
    /// resolver's key checks nothing reached the pane after its own
    /// acceptance ([`Bridge::press`](super::state::Bridge::press)).
    pub(super) last_effect: Option<GlobalPosition>,
    /// Timestamp of the latest agent progress event folded into this session (#109).
    pub(super) last_progress_at_ms: Option<i64>,
}

/// The model label an execution of `engine` was launched on, as its
/// `execution.started` records it (`launch`'s `model`): an engine besides
/// Claude Code's only ([`SessionView::model_label`]).
pub(super) fn launched_label(engine: &str, launch: Option<&LaunchSummary>) -> Option<String> {
    launch
        .and_then(|launch| launch.model.clone())
        .filter(|_| engine != crate::driver::DEFAULT)
}

impl SessionView {
    /// Start a session's view from its first event.
    pub(super) fn from_event(event: &NewEvent) -> Self {
        Self {
            agent_id: event.agent_id.clone(),
            unfinished: HashSet::new(),
            native: None,
            seen_claude_events: HashSet::new(),
            natives: HashSet::new(),
            transcript_read: false,
            model: ModelProfile::Default,
            engine: crate::driver::DEFAULT.to_string(),
            model_label: None,
            active: None,
            recorded_head: None,
            latest: None,
            steps: HashMap::new(),
            last_message: None,
            inputs: Inputs::default(),
            accepted_at: HashMap::new(),
            last_effect: None,
            last_progress_at_ms: None,
        }
    }

    pub(super) fn fold_progress(&mut self, record: &EventRecord) {
        let kind = &record.event.kind;
        let is_progress = matches!(
            kind,
            EventKind::MessageReceived {}
                | EventKind::ToolStarted { .. }
                | EventKind::ToolCompleted { .. }
                | EventKind::TurnStopped { .. }
                | EventKind::JobStarted { .. }
                | EventKind::JobEnded { .. }
                | EventKind::CommandStepped {
                    step: CommandStep::Typed,
                    ..
                }
        ) || matches!(
            kind,
            EventKind::ArtifactCommitted { reason, .. }
                if *reason != CheckpointReason::BaseMerged
        );
        if is_progress
            && self
                .last_progress_at_ms
                .is_none_or(|prev| record.recorded_at.0 >= prev)
        {
            self.last_progress_at_ms = Some(record.recorded_at.0);
        }
    }

    /// Fold the command steps and the latest prompt.
    pub(super) fn fold_steps(&mut self, record: &EventRecord) {
        let event = &record.event;
        match &event.kind {
            EventKind::CommandStepped {
                command_id,
                step,
                workspace,
            } if event.source == Source::Bridge => {
                let steps = self.steps.entry(*command_id).or_default();
                match step {
                    CommandStep::Mounted => {
                        steps.mounted.clone_from(workspace);
                        steps.released = false;
                        steps.mounts = steps.mounts.saturating_add(1);
                    }
                    CommandStep::MountReleased => {
                        if workspace.is_none() || steps.mounted.as_ref() == workspace.as_ref() {
                            steps.released = true;
                        }
                    }
                    CommandStep::Typing => steps.typing.record_typing(record.position),
                    CommandStep::Typed => {
                        steps.typing.record_typed();
                        self.last_effect = Some(record.position);
                        if let Some(execution) = event.execution_id.clone() {
                            self.inputs.typed = Some((execution, record.position, *command_id));
                            self.inputs
                                .command_completed
                                .retain(|cmd, _| *cmd >= *command_id);
                        }
                    }
                    CommandStep::Waiting => {
                        self.inputs
                            .waiting
                            .insert(*command_id, event.execution_id.clone());
                    }
                    // A key's steps say nothing of the session's inputs:
                    // no input was typed, and none waits for an answer.
                    CommandStep::Pressing => {
                        if steps.press == Press::Due {
                            steps.press = Press::Pressing;
                        }
                    }
                    CommandStep::Pressed => {
                        steps.press = Press::Pressed;
                        self.last_effect = Some(record.position);
                    }
                    CommandStep::PressAborted => {
                        if steps.press != Press::Pressed {
                            steps.press = Press::Aborted;
                        }
                    }
                }
            }
            EventKind::CommandFinished { command_id, .. } => {
                self.unfinished.remove(command_id);
                self.inputs.waiting.remove(command_id);
                self.accepted_at.remove(command_id);
            }
            EventKind::CommandAccepted { command_id } => {
                self.unfinished.insert(*command_id);
                self.accepted_at.insert(*command_id, record.position);
            }
            EventKind::ScreenObserved {
                state: ScreenState::Ready,
                ..
            } if event.source == Source::Bridge => {
                if let Some(execution) = event.execution_id.clone() {
                    self.inputs.ready = Some((execution, record.position));
                }
            }
            EventKind::TurnStopped { .. } | EventKind::TurnFailed { .. } => {
                if let Some(execution) = event.execution_id.clone() {
                    self.inputs.turn_end = Some((execution, record.position));
                }
            }
            EventKind::ExecutionEnded { cause, .. } if event.source == Source::Bridge => {
                if let Some(execution) = event.execution_id.clone() {
                    self.inputs.ended.insert(execution, *cause);
                }
            }
            EventKind::ExecutionStarted { command_id, .. } => {
                self.steps.entry(*command_id).or_default().started = true;
            }
            EventKind::MessageReceived {} => {
                if let Some(execution) = event.execution_id.clone() {
                    self.last_message = Some((execution, record.position));
                }
            }
            EventKind::MessageTaken { command_id } | EventKind::MessageActed { command_id, .. } => {
                self.inputs
                    .record_command_completed(*command_id, event.execution_id.as_ref());
            }
            _ => {}
        }
    }

    /// Whether the typing of `command` into `execution` is due, done or
    /// unknown, from the log.
    pub(super) fn typing(&self, command: CommandId, execution: &ExecutionId) -> Typing {
        let Some(steps) = self.steps.get(&command) else {
            return Typing::Due;
        };
        match steps.typing {
            TypingStep::Typed { .. } => Typing::Done,
            TypingStep::Due => Typing::Due,
            TypingStep::TypingAt(at) => {
                let arrived = self
                    .last_message
                    .as_ref()
                    .is_some_and(|(seen, position)| seen == execution && *position > at);
                if arrived {
                    Typing::Done
                } else {
                    Typing::Unknown
                }
            }
        }
    }

    /// Whether the input typed last into `execution` has been answered, so
    /// another may be typed: nothing was typed into it yet, or since the
    /// last `typed` the Bridge recorded a ready screen, the last typed
    /// command was taken or acted (`message.taken` / `message.acted`), or the
    /// engine ended a turn (`turn.stopped` / `turn.failed`) in `execution`. A
    /// ready screen read before a typing is consumed by it (the rule the
    /// Observer's snapshot applies), so two inputs never land in one prompt.
    pub(super) fn answered(&self, execution: &ExecutionId) -> bool {
        let Some((typed_in, typed_at, typed_cmd)) = &self.inputs.typed else {
            return true;
        };
        if typed_in != execution {
            return true;
        }
        if after(self.inputs.ready.as_ref(), execution, *typed_at) {
            return true;
        }
        if self
            .inputs
            .command_completed
            .get(typed_cmd)
            .is_some_and(|seen_in| seen_in.as_ref().is_none_or(|seen| seen == execution))
        {
            return true;
        }
        after(self.inputs.turn_end.as_ref(), execution, *typed_at)
    }

    /// Fold what recovery needs to compare the agent's branch with the log:
    /// the commit last recorded for it and the latest execution.
    pub(super) fn fold_branch(&mut self, record: &EventRecord) {
        let event = &record.event;
        match &event.kind {
            EventKind::ExecutionStarted { fork, .. } => {
                if let Some(execution) = event.execution_id.clone() {
                    self.latest = Some((execution, record.position, false));
                }
                if let Some(fork) = fork {
                    self.recorded_head = Some((fork.commit.clone(), record.position));
                }
            }
            EventKind::ExecutionEnded { .. } if event.source == Source::Bridge => {
                if let Some((execution, _, ended)) = self.latest.as_mut()
                    && event.execution_id.as_ref() == Some(execution)
                {
                    *ended = true;
                }
            }
            EventKind::ArtifactCommitted { artifact, .. } => {
                self.recorded_head = Some((artifact.commit.clone(), record.position));
            }
            _ => {}
        }
    }
}

pub(super) fn fold_checkpoint_state(view: &mut SessionView, kind: &EventKind) {
    let Some(active) = view.active.as_mut() else {
        return;
    };
    match kind {
        EventKind::ArtifactCommitted { reason, .. } if *reason != CheckpointReason::BaseMerged => {
            active.checkpoint = None;
        }
        other => {
            if let Some(reason) = other.checkpoint_reason() {
                active.checkpoint = Some(reason);
            }
        }
    }
}
