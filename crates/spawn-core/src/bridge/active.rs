//! A live execution as the Bridge holds it ([`Active`]): its binding to a
//! native session, its ending, its terminal kill and its watches.

use std::collections::HashSet;

use super::follow::{Binding, Follow};
use crate::driver::{AgentDriver, driver_or_default};
use crate::event::{CheckpointReason, EndCause, EventKind, EventRecord, ModelProfile};
use crate::id::{ExecutionId, SessionId, TerminalName, WorkspaceId};

/// Why a pass wants a live execution's pane read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wanted {
    /// A command is in flight, a reading awaits its twin, or the transcript
    /// has just held still: read it now.
    Now,
    /// Nothing changed for [`BridgeConfig::screen_refresh`](super::config::BridgeConfig::screen_refresh): the backstop.
    Backstop,
    /// Nothing to read.
    Nothing,
}

/// What one start asks for. Grouped so that [`Bridge::start`](super::state::Bridge::start) keeps a
/// readable parameter list.
pub(super) struct Begin<'a> {
    pub(super) prompt: &'a str,
    pub(super) parent: Option<&'a SessionId>,
    /// A session to resume.
    pub(super) native: Option<&'a str>,
    /// Where a new branch starts (`start {from}`).
    pub(super) from: Option<&'a str>,
    /// Models the engine runs on; unset keeps the session's last profile.
    pub(super) model: Option<ModelProfile>,
    /// The model an engine told its model at launch runs, by its own label
    /// (`start {model_label}`); unset, the host's (`SPAWN_AGY_MODEL`).
    pub(super) model_label: Option<&'a str>,
    /// The engine's driver: the start's engine, or the session's for a
    /// resume.
    pub(super) driver: &'static dyn AgentDriver,
}

/// An end the Bridge found: its cause, the exit code the runner wrote and
/// the signal that killed the engine (one of the two codes is set when the
/// end has one). It is what `execution.ended` records, and the recovery
/// reads it to classify the end.
pub(super) type Ending = (EndCause, Option<i32>, Option<i32>);

/// Running execution of one session.
#[derive(Debug, Clone)]
pub(super) struct Active {
    pub(super) execution_id: ExecutionId,
    pub(super) workspace: WorkspaceId,
    /// The driver of the engine it runs, from its `execution.started`.
    pub(super) driver: &'static dyn AgentDriver,
    /// A tool or turn finished after the last commit.
    // ponytail: an `Unchanged` commit writes no event, so after a refold an
    // idle session repeats one no-op commit per tick; record attempts if
    // Workspace calls get expensive.
    pub(super) checkpoint: Option<CheckpointReason>,
    /// The runner reported the engine exit; cleanup is still due.
    pub(super) reported_end: Option<Ending>,
    /// The end committed its final checkpoint and killed the terminal
    /// (`execution.unmounting`): what is left is the unmount and the record.
    pub(super) unmounting: bool,
    /// What the Bridge has read of the engine's files and screen.
    pub(super) follow: Follow,
    /// When its `execution.started` was recorded (the record's time, epoch
    /// ms), the same after a restart: a prompt of an engine that names its
    /// own session ([`Bridge::bind_reported`](super::state::Bridge::bind_reported)) older than this (less
    /// [`BIND_SKEW_MS`](super::stamps::BIND_SKEW_MS)) was not typed into this execution.
    pub(super) started_at: u64,
    /// The conversations below the engine's home
    /// ([`AgentDriver::session_scan_dir`]) that were there before a fresh
    /// start launched it: none of them is this execution's, so the scan
    /// never binds one. Empty after a restart (the start's listing is gone)
    /// and for a resume.
    pub(super) preexisting_natives: HashSet<String>,
}

impl Active {
    /// An execution as its `execution.started` `record` has it (its
    /// workspace as the store names it now), with the record's time; `None`
    /// for any other record.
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
            // The execution's lines are the ones after where the transcript
            // ended when it started, after a restart too. A resume runs a
            // session already named: its engine reports no new one.
            follow: Follow {
                offset: transcript_from.unwrap_or(0),
                binding: Binding::resumed(transcript_from.is_some()),
                ..Follow::default()
            },
        })
    }

    /// The terminal that hosts the execution: always `spawn-<execution>`,
    /// so it is derived, never stored.
    pub(super) fn terminal(&self) -> TerminalName {
        TerminalName::for_execution(&self.execution_id)
    }
}
