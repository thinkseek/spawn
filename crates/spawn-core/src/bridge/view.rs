//! What the log says of one session ([`SessionView`]): its execution, its

use std::collections::{HashMap, HashSet};

use super::active::Active;
use super::steps_state::{Inputs, Press, Steps, Typing, TypingStep, after};
use crate::event::{
    CheckpointReason, CommandStep, EventKind, EventRecord, GlobalPosition, LaunchSummary,
    ModelProfile, NewEvent, Source,
};
use crate::id::{AgentId, CommandId, CommitId, ExecutionId};
use crate::screen::ScreenState;

#[derive(Debug, Clone)]
pub(super) struct SessionView {
    pub(super) agent_id: AgentId,
    pub(super) unfinished: HashSet<CommandId>,
    pub(super) native: Option<String>,
    pub(super) seen_claude_events: HashSet<String>,
    pub(super) natives: HashSet<String>,
    pub(super) transcript_read: bool,
    pub(super) model: ModelProfile,
    pub(super) engine: String,
    pub(super) model_label: Option<String>,
    pub(super) active: Option<Active>,
    pub(super) recorded_head: Option<(CommitId, GlobalPosition)>,
    pub(super) latest: Option<(ExecutionId, GlobalPosition, bool)>,
    pub(super) steps: HashMap<CommandId, Steps>,
    pub(super) last_message: Option<(ExecutionId, GlobalPosition)>,
    pub(super) inputs: Inputs,
    pub(super) accepted_at: HashMap<CommandId, GlobalPosition>,
    pub(super) last_effect: Option<GlobalPosition>,
    pub(super) last_progress_at_ms: Option<i64>,
}

pub(super) fn launched_label(engine: &str, launch: Option<&LaunchSummary>) -> Option<String> {
    launch
        .and_then(|launch| launch.model.clone())
        .filter(|_| engine != crate::driver::DEFAULT)
}

impl SessionView {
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
