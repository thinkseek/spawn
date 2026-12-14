#![cfg(test)]
//! Stand-in stores and hosts shared by the trust-guard contract.

use std::sync::{Arc, Mutex};

use super::rig::{resumable_agent, resumable_session};
use crate::command::{CommandAction, NamedKey, Submission};
use crate::id::{CommandId, IdempotencyKey, Principal, TerminalName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, Launch, TerminalError, TerminalHost};

pub(super) fn submit_key(
    store: &Arc<MemoryStore>,
    principal: &str,
    key: &str,
    named: NamedKey,
) -> CommandId {
    store
        .submit(
            &Principal::new(principal).expect("principal"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new(key).expect("key"),
                action: CommandAction::Key { key: named },
            },
        )
        .expect("submit")
}

pub(super) fn styled_claude_trust(select_yes: bool) -> crate::tui::TuiSnapshot {
    let raw_vt = if select_yes {
        "\x1b[H\x1b[2JQuick safety check: Is this a project you created or one you trust?\r\n\
             \x1b[0;7my. Yes, I trust this folder\x1b[0m\r\n\
             n. No, exit\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\x1b[2;1H\x1b[?9001l"
    } else {
        "\x1b[H\x1b[2JQuick safety check: Is this a project you created or one you trust?\r\n\
             y. Yes, I trust this folder\r\n\
             \x1b[0;7mn. No, exit\x1b[0m\r\n\
             Enter y/n:\r\n\
             Enter to confirm · Esc to cancel\r\n\x1b[3;1H\x1b[?9001l"
    };
    crate::tui::TuiSnapshot::from_styled_vt(
        crate::tui::RawStyledSnapshot {
            address: "t1",
            cols: 120,
            rows: 40,
            live_state: crate::tui::TerminalLiveState::Live { pid: Some(7) },
            title: None,
            raw_vt,
        },
        crate::tui::SnapshotObservation::default(),
    )
}

pub(super) struct ShiftingHost {
    pub(super) inner: Arc<MemoryStore>,
    pub(super) shifts: Mutex<std::collections::VecDeque<(TerminalName, crate::tui::TuiSnapshot)>>,
}

impl TerminalHost for ShiftingHost {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.inner.start(launch)
    }
    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.inner.stage_text(terminal, workspace, text)
    }
    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner.submit_staged(terminal, workspace)
    }
    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.inner.send_keys(terminal, workspace, keys)
    }
    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner.is_alive(terminal, workspace)
    }
    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.inner.capture_tail(terminal, workspace, lines)
    }
    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<crate::tui::TuiSnapshot>, TerminalError> {
        self.inner.capture_snapshot(terminal, workspace)
    }
    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &crate::tui::KeyChordSequence,
        expected_guard: Option<crate::port::KeyGuard>,
    ) -> Result<(), crate::port::KeySendError> {
        if let Some((target, mutated)) = self.shifts.lock().expect("shift").pop_front() {
            self.inner.set_snapshot(&target, mutated);
        }
        self.inner
            .send_key_chords(terminal, workspace, keys, expected_guard)
    }
    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.inner.read_from(workspace, path, offset)
    }
    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        self.inner.write_new(workspace, path, bytes)
    }
    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner.terminate(terminal, workspace)
    }
}
