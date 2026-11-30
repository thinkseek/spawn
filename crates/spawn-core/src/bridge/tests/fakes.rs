#![cfg(test)]
//! Stand-in stores, queues and hosts shared by several topics.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::rig::{resumable_agent, resumable_session};
use crate::command::{CommandAction, NamedKey, Outcome, Submission};
use crate::event::{CommandStep, EventKind, GlobalPosition};
use crate::id::{
    BranchName, CommandId, ExecutionId, IdempotencyKey, Principal, TerminalName, WorkspaceId,
};
use crate::memory::MemoryStore;
use crate::port::{
    BridgeShard, CommandQueue, EventLog, Launch, ShardCoverage, StoreError, TerminalError,
    TerminalHost, WorkspaceError, WorkspaceStore,
};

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

pub(super) struct ConcurrentCommits {
    pub(super) inner: Arc<MemoryStore>,
    pub(super) bound: usize,
    pub(super) active: AtomicUsize,
    pub(super) peak: AtomicUsize,
    entered: Mutex<usize>,
    cv: Condvar,
}

impl ConcurrentCommits {
    pub(super) fn with_bound(inner: Arc<MemoryStore>, bound: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            bound,
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            entered: Mutex::new(0),
            cv: Condvar::new(),
        })
    }
}

impl WorkspaceStore for ConcurrentCommits {
    fn project(&self) -> &str {
        self.inner.project()
    }
    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<crate::port::Branch, WorkspaceError> {
        self.inner.ensure_branch(branch, from)
    }
    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.inner.mount(branch)
    }
    fn commit(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<crate::port::Commit, WorkspaceError> {
        let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(cur, Ordering::SeqCst);
        {
            let mut entered = self.entered.lock().expect("entered");
            *entered += 1;
            self.cv.notify_all();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while *entered < self.bound {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, _) = self.cv.wait_timeout(entered, rem).expect("wait");
                entered = next;
            }
        }
        let out = self.inner.commit(workspace, message);
        self.active.fetch_sub(1, Ordering::SeqCst);
        out
    }
    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.inner.unmount(workspace)
    }
    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.inner.is_mounted(workspace)
    }
    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.inner.notices(workspace)
    }
    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        self.inner.notices_told(workspace, notices);
    }
    fn branch_head(
        &self,
        branch: &BranchName,
    ) -> Result<Option<crate::id::CommitId>, WorkspaceError> {
        self.inner.branch_head(branch)
    }
}

pub(super) struct RecordedQueue {
    pub(super) inner: Arc<MemoryStore>,
    pub(super) releases: Mutex<Vec<(CommandId, Duration)>>,
    /// The workers whose engine checks were recorded, in order.
    pub(super) engine_checks: Mutex<Vec<String>>,
}

impl RecordedQueue {
    pub(super) fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            releases: Mutex::new(Vec::new()),
            engine_checks: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn take_releases(&self) -> Vec<(CommandId, Duration)> {
        std::mem::take(&mut *self.releases.lock().expect("releases"))
    }
}

impl CommandQueue for RecordedQueue {
    fn recover_worker(
        &self,
        worker: &str,
    ) -> Result<(Box<dyn crate::port::CommandOwnership>, usize), StoreError> {
        self.inner.recover_worker(worker)
    }

    fn recover_worker_for_shard(
        &self,
        worker: &str,
        shard: BridgeShard,
    ) -> Result<(Box<dyn crate::port::CommandOwnership>, usize), StoreError> {
        self.inner.recover_worker_for_shard(worker, shard)
    }

    fn shard_coverage(&self) -> Result<Option<ShardCoverage>, StoreError> {
        self.inner.shard_coverage()
    }

    fn record_engine_check(&self, worker: &str) -> Result<(), StoreError> {
        self.engine_checks
            .lock()
            .expect("engine checks")
            .push(worker.to_string());
        Ok(())
    }

    fn submit(
        &self,
        principal: &Principal,
        submission: &crate::command::Submission,
    ) -> Result<CommandId, StoreError> {
        self.inner.submit(principal, submission)
    }
    fn claim(
        &self,
        worker: &str,
        ttl: Duration,
    ) -> Result<Option<crate::command::Claimed>, StoreError> {
        self.inner.claim(worker, ttl)
    }
    fn claim_for_shard(
        &self,
        worker: &str,
        ttl: Duration,
        shard: BridgeShard,
    ) -> Result<Option<crate::command::Claimed>, StoreError> {
        self.inner.claim_for_shard(worker, ttl, shard)
    }
    fn finish(
        &self,
        claimed: &crate::command::Claimed,
        outcome: &Outcome,
    ) -> Result<(), StoreError> {
        self.inner.finish(claimed, outcome)
    }
    fn release(
        &self,
        claimed: &crate::command::Claimed,
        retry_in: Duration,
    ) -> Result<(), StoreError> {
        self.releases
            .lock()
            .expect("releases")
            .push((claimed.command_id, retry_in));
        self.inner.release(claimed, retry_in)
    }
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

pub(super) fn count_abort_steps(store: &MemoryStore, execution: &ExecutionId) -> usize {
    store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .filter(|record| {
            record.event.execution_id.as_ref() == Some(execution)
                && matches!(
                    record.event.kind,
                    EventKind::CommandStepped {
                        step: CommandStep::PressAborted,
                        ..
                    }
                )
        })
        .count()
}
