//! A live execution as the Bridge holds it ([`Active`]): its binding to a

use std::collections::HashSet;

use super::follow::{Binding, Follow};
use crate::driver::{AgentDriver, driver_or_default};
use crate::event::{CheckpointReason, EndCause, EventKind, EventRecord, ModelProfile};
use crate::id::{ExecutionId, SessionId, TerminalName, WorkspaceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wanted {
    /// A command is in flight, a reading awaits its twin, or the transcript
    Now,
    /// Nothing changed for [`BridgeConfig::screen_refresh`](super::config::BridgeConfig::screen_refresh): the backstop.
    Backstop,
    /// Nothing to read.
    Nothing,
}

pub(super) struct Begin<'a> {
    pub(super) prompt: &'a str,
    pub(super) parent: Option<&'a SessionId>,
    pub(super) native: Option<&'a str>,
    pub(super) from: Option<&'a str>,
    pub(super) model: Option<ModelProfile>,
    pub(super) model_label: Option<&'a str>,
    pub(super) driver: &'static dyn AgentDriver,
}

pub(super) type Ending = (EndCause, Option<i32>, Option<i32>);

#[derive(Debug, Clone)]
pub(super) struct Active {
    pub(super) execution_id: ExecutionId,
    pub(super) workspace: WorkspaceId,
    pub(super) driver: &'static dyn AgentDriver,
    pub(super) checkpoint: Option<CheckpointReason>,
    pub(super) reported_end: Option<Ending>,
    pub(super) unmounting: bool,
    pub(super) follow: Follow,
    pub(super) started_at: u64,
    pub(super) preexisting_natives: HashSet<String>,
}

impl Active {
    pub(super) fn started(record: &EventRecord, workspace: WorkspaceId) -> Option<Self> {
        let EventKind::ExecutionStarted {
            engine,
            transcript_from,
            ..
        } = &record.event.kind
        else {
            return None;
        };
        let transcript_from = *transcript_from;
        Some(Self {
            execution_id: record.event.execution_id.clone()?,
            workspace,
            driver: driver_or_default(engine),
            started_at: u64::try_from(record.recorded_at.0).unwrap_or(0),
            preexisting_natives: HashSet::new(),
            checkpoint: None,
            reported_end: None,
            unmounting: false,
            follow: Follow {
                offset: transcript_from.unwrap_or(0),
                binding: Binding::resumed(transcript_from.is_some()),
                ..Follow::default()
            },
        })
    }

    pub(super) fn terminal(&self) -> TerminalName {
        TerminalName::for_execution(&self.execution_id)
    }
}
