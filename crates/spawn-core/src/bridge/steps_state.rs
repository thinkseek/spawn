//! A session's inputs and a command's recorded steps ([`Inputs`],
//! [`Steps`]), and the keys its mount steps are recorded under.

use std::collections::{BTreeMap, HashMap};

use crate::event::{EndCause, GlobalPosition};
use crate::id::{CommandId, ExecutionId, WorkspaceId};

/// What the log says about a session's inputs: which wait for their turn,
/// and whether the input typed last has been answered, so the next goes on
/// a ready screen of its own. All of it is folded from the log, so a
/// restarted Bridge carries on with it.
#[derive(Debug, Clone, Default)]
pub(super) struct Inputs {
    /// Unfinished inputs with a `waiting` step, each with the execution it
    /// waited on.
    pub(super) waiting: BTreeMap<CommandId, Option<ExecutionId>>,
    /// How each ended execution of the session ended.
    pub(super) ended: HashMap<ExecutionId, EndCause>,
    /// The latest `typed` step (a prompt's or an input's), together with its
    /// command id so per-command completion signals (`message.taken` /
    /// `message.acted`) match only the last typed command.
    pub(super) typed: Option<(ExecutionId, GlobalPosition, CommandId)>,
    /// The latest screen the Bridge recorded as ready.
    pub(super) ready: Option<(ExecutionId, GlobalPosition)>,
    /// The latest end of a turn in the engine's transcript.
    pub(super) turn_end: Option<(ExecutionId, GlobalPosition)>,
    /// Per-command structured completion signals (`message.taken` or
    /// `message.acted`), paired with the `execution_id` recorded on the
    /// event (`None` for session-scoped `message.acted` records).
    pub(super) command_completed: HashMap<CommandId, Option<ExecutionId>>,
}

impl Inputs {
    /// Record a per-command completion signal (`message.taken` or
    /// `message.acted`) unless it belongs to an older command than `typed`.
    pub(super) fn record_command_completed(
        &mut self,
        command_id: CommandId,
        execution_id: Option<&ExecutionId>,
    ) {
        if self
            .typed
            .as_ref()
            .is_some_and(|(_, _, typed_cmd)| command_id < *typed_cmd)
        {
            return;
        }
        let slot = self.command_completed.entry(command_id).or_insert(None);
        if slot.is_none()
            && let Some(exec) = execution_id
        {
            *slot = Some(exec.clone());
        }
    }
}

/// `at` is later than `than` in the same execution.
pub(super) fn after(
    at: Option<&(ExecutionId, GlobalPosition)>,
    execution: &ExecutionId,
    than: GlobalPosition,
) -> bool {
    at.is_some_and(|(seen, position)| seen == execution && *position > than)
}

/// Recorded typing progression for one command ([`CommandStep::Typing`] / [`CommandStep::Typed`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TypingStep {
    /// No typing recorded yet.
    #[default]
    Due,
    /// `typing` was recorded at this global position, not yet `typed`.
    TypingAt(GlobalPosition),
    /// `typed` succeeded (retaining any prior `typing_at` position for binding / snapshots).
    Typed { started_at: Option<GlobalPosition> },
}

impl TypingStep {
    pub(super) const fn typing_at(self) -> Option<GlobalPosition> {
        match self {
            Self::Due => None,
            Self::TypingAt(pos) => Some(pos),
            Self::Typed { started_at } => started_at,
        }
    }

    pub(super) const fn is_typed(self) -> bool {
        matches!(self, Self::Typed { .. })
    }

    pub(super) fn record_typing(&mut self, pos: GlobalPosition) {
        *self = match *self {
            Self::Typed { .. } => Self::Typed {
                started_at: Some(pos),
            },
            Self::Due | Self::TypingAt(_) => Self::TypingAt(pos),
        };
    }

    pub(super) fn record_typed(&mut self) {
        *self = Self::Typed {
            started_at: self.typing_at(),
        };
    }

    pub(super) const fn from_parts(typing_at: Option<GlobalPosition>, typed: bool) -> Self {
        if typed {
            Self::Typed {
                started_at: typing_at,
            }
        } else if let Some(pos) = typing_at {
            Self::TypingAt(pos)
        } else {
            Self::Due
        }
    }
}

/// The recorded steps of one command ([`CommandStep`](crate::event::CommandStep)).
#[derive(Debug, Clone, Default)]
pub(super) struct Steps {
    /// The start mounted this workspace.
    pub(super) mounted: Option<WorkspaceId>,
    /// How many `CommandStep::Mounted` events were recorded for this command.
    pub(super) mounts: u32,
    /// That mount went again before an execution used it.
    pub(super) released: bool,
    /// The command's execution started.
    pub(super) started: bool,
    /// How far typing went for this command.
    pub(super) typing: TypingStep,
    /// How far the command's key went (a key command's steps).
    pub(super) press: Press,
}

pub(super) fn mounted_key(command: CommandId, generation: u32) -> String {
    if generation <= 1 {
        format!("{command}:mounted")
    } else {
        format!("{command}:mounted:{generation}")
    }
}

pub(super) fn mount_released_key(command: CommandId, generation: u32) -> String {
    if generation <= 1 {
        format!("{command}:mount_released")
    } else {
        format!("{command}:mount_released:{generation}")
    }
}

/// How far a key command's key went, by its steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Press {
    /// Nothing recorded: the key is due.
    #[default]
    Due,
    /// `pressing` recorded and no `pressed`/`press_aborted`: it may have reached the pane.
    Pressing,
    /// `pressed`: it was sent.
    Pressed,
    /// `press_aborted`: guarded delivery aborted before sending any key.
    Aborted,
}

/// What a retried command's typing comes to ([`SessionView::typing`](super::view::SessionView::typing)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Typing {
    /// Nothing was typed yet.
    Due,
    /// It was typed: the record says so, or the engine's transcript has a
    /// prompt after the record that typing began.
    Done,
    /// Typing began and nothing says whether it reached the engine; it is
    /// not typed again.
    Unknown,
}
