//! A session's inputs and a command's recorded steps ([`Inputs`],

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::event::{EndCause, GlobalPosition};
use crate::id::{CommandId, ExecutionId, WorkspaceId};

#[derive(Debug, Clone, Default)]
pub(super) struct Inputs {
    pub(super) waiting: BTreeMap<CommandId, Option<ExecutionId>>,
    pub(super) ended: HashMap<ExecutionId, EndCause>,
    pub(super) typed: Option<(ExecutionId, GlobalPosition, CommandId)>,
    pub(super) ready: Option<(ExecutionId, GlobalPosition)>,
    pub(super) turn_end: Option<(ExecutionId, GlobalPosition)>,
    pub(super) command_completed: HashMap<CommandId, Option<ExecutionId>>,
}

impl Inputs {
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

pub(super) fn after(
    at: Option<&(ExecutionId, GlobalPosition)>,
    execution: &ExecutionId,
    than: GlobalPosition,
) -> bool {
    at.is_some_and(|(seen, position)| seen == execution && *position > than)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TypingStep {
    #[default]
    Due,
    TypingAt(GlobalPosition),
    Typed {
        started_at: Option<GlobalPosition>,
    },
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

#[derive(Debug, Clone, Default)]
pub(super) struct Steps {
    pub(super) mounted: Option<WorkspaceId>,
    pub(super) mounts: u32,
    pub(super) released: bool,
    pub(super) started: bool,
    pub(super) typing: TypingStep,
    pub(super) press: Press,
}

fn mount_step_key(command: CommandId, step: &str, generation: u32) -> String {
    if generation <= 1 {
        format!("{command}:{step}")
    } else {
        format!("{command}:{step}:{generation}")
    }
}

pub(super) fn mounted_key(command: CommandId, generation: u32) -> String {
    mount_step_key(command, "mounted", generation)
}

pub(super) fn mount_released_key(command: CommandId, generation: u32) -> String {
    mount_step_key(command, "mount_released", generation)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Press {
    #[default]
    Due,
    Pressing,
    Pressed,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Typing {
    Due,
    Done,
    Unknown,
}
