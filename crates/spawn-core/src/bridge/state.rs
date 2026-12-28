//! The Bridge itself ([`Bridge`]) and its drop, which retries abandoned

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::archive_state::{ArchiveEvents, EndedArchive};
use super::config::BridgeConfig;
use super::mounts::{AbandonedMount, PendingMount};
use super::prompt_state::{PreparedStart, PromptProgress};
use super::view::SessionView;
use crate::command::{Claimed, Outcome};
use crate::event::{GlobalPosition, NewEvent};
use crate::id::{AgentId, CommandId, ExecutionId, SessionId, TerminalName};
use crate::port::{
    CommandQueue, EventLog, Runner, SessionFoldSnapshotStore, TerminalHost, TranscriptArchive,
    WorkspaceStore,
};
use crate::time::Clock;

/// Agent Bridge.
pub struct Bridge {
    pub(super) log: Arc<dyn EventLog>,
    pub(super) queue: Arc<dyn CommandQueue>,
    pub(super) ownership: Option<Box<dyn crate::port::CommandOwnership>>,
    pub(super) workspaces: Arc<dyn WorkspaceStore>,
    pub(super) terminals: Arc<dyn TerminalHost>,
    pub(super) config: BridgeConfig,
    pub(super) cursor: GlobalPosition,
    pub(super) sessions: HashMap<SessionId, SessionView>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) unrecorded_commits: std::sync::Mutex<HashMap<SessionId, Vec<NewEvent>>>,
    pub(super) warned: std::sync::Mutex<HashMap<SessionId, HashSet<String>>>,
    pub(super) transcripts: Option<Arc<dyn TranscriptArchive>>,
    pub(super) archive_mask: Option<Arc<dyn crate::port::ArchiveMask>>,
    pub(super) start_hook: Option<Arc<dyn crate::port::StartWorkspaceHook>>,
    pub(super) execution_admission: Option<Arc<dyn crate::port::ExecutionAdmission>>,
    pub(super) ended_archives: std::sync::Mutex<BTreeMap<(AgentId, String), EndedArchive>>,
    pub(super) archive_events: std::sync::Mutex<HashMap<(AgentId, String), ArchiveEvents>>,
    pub(super) archive_keys: std::sync::atomic::AtomicU64,
    pub(super) pass_started: i64,
    pub(super) held: HashMap<CommandId, Claimed>,
    pub(super) backstops: std::sync::atomic::AtomicUsize,
    pub(super) runners: Option<HashMap<TerminalName, Runner>>,
    pub(super) prepared: HashMap<CommandId, PreparedStart>,
    pub(super) prompting: HashMap<CommandId, PromptProgress>,
    pub(super) preexisting: HashMap<ExecutionId, HashSet<String>>,
    pub(super) mounting: HashMap<CommandId, PendingMount>,
    pub(super) abandoned_mounts: Vec<AbandonedMount>,
    pub(super) kill_threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    pub(super) stray_notes: Vec<String>,
    pub(super) liveness_recoveries: HashMap<SessionId, i64>,
    pub(super) engine_check_recorded: Option<(i64, Vec<ExecutionId>)>,
    pub(super) lookup_failed: std::sync::atomic::AtomicBool,
    pub(super) fold_snapshots: Option<Arc<dyn SessionFoldSnapshotStore>>,
    pub(super) fold_watermarks: HashMap<SessionId, u64>,
    pub(super) session_watermark: HashMap<SessionId, u64>,
    pub(super) fold_flushed_watermark: HashMap<SessionId, u64>,
    pub(super) fold_last_flush_ms: i64,
    pub(super) fold_flush_interval: Duration,
}

const KILL_DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

impl Drop for Bridge {
    fn drop(&mut self) {
        if !self.abandoned_mounts.is_empty() {
            let caught_up = self.catch_up().is_ok();
            self.retry_abandoned_mounts(caught_up);
        }
        let mounting = std::mem::take(&mut self.mounting);
        for pending in mounting.values() {
            pending.cancel.store(true, Ordering::SeqCst);
        }
        let drain = self.config.mount_drain;
        let now = std::time::Instant::now();
        let deadline = now.checked_add(drain).unwrap_or(now);
        let mut left = 0;
        for (command_id, pending) in mounting {
            while !pending.handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if !pending.handle.is_finished() {
                left += 1;
                self.reap_detached_mount(command_id, pending);
                continue;
            }
            if let Ok(Ok(workspace)) = pending.handle.join() {
                let caught_up = self.catch_up().is_ok();
                self.release_abandoned_mount(
                    pending.agent_id,
                    pending.session_id,
                    command_id,
                    workspace,
                    caught_up,
                );
            }
        }
        if left > 0 {
            eprintln!(
                "bridge: {left} mount(s) still waiting after {} ms; left detached",
                drain.as_millis()
            );
        }
        for mut abandoned in std::mem::take(&mut self.abandoned_mounts) {
            if abandoned.unmounted {
                eprintln!(
                    "bridge: dropped after unmounting workspace {} for {} without recording mount_released",
                    abandoned.workspace, abandoned.command_id
                );
                continue;
            }
            if abandoned.recorded_generation.is_none() {
                abandoned.recorded_generation = self.persist_abandoned_mount(
                    &abandoned.agent_id,
                    &abandoned.session_id,
                    abandoned.command_id,
                    &abandoned.workspace,
                );
            }
            eprintln!(
                "bridge: dropped with unmounted workspace {} for {} ({})",
                abandoned.workspace,
                abandoned.command_id,
                if abandoned.recorded_generation.is_some() {
                    "recorded for orphan recovery"
                } else {
                    "not recorded for orphan recovery"
                }
            );
        }
        let threads = std::mem::take(
            &mut *self
                .kill_threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let now = std::time::Instant::now();
        let deadline = now.checked_add(KILL_DRAIN).unwrap_or(now);
        let mut left = 0;
        for thread in threads {
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                left += 1;
            }
        }
        if left > 0 {
            eprintln!(
                "bridge: {left} kill(s) still waiting for their processes after {} s; left running",
                KILL_DRAIN.as_secs()
            );
        }
    }
}

impl Bridge {
    /// Join a mount worker that outlived the drop drain and clean up the
    /// workspace it materializes, so a detached mount never leaks silently.
    fn reap_detached_mount(&self, command_id: CommandId, pending: PendingMount) {
        let workspaces = Arc::clone(&self.workspaces);
        let log = Arc::clone(&self.log);
        let after = self.cursor;
        let spawned = std::thread::Builder::new()
            .name("bridge-mount-reaper".to_owned())
            .spawn(move || {
                if let Ok(Ok(workspace)) = pending.handle.join() {
                    let ready = || {
                        super::mounts::unmount_still_safe(&log, &workspaces, &workspace, after)
                    };
                    if let Err(error) = workspaces.unmount_when(&workspace, &ready) {
                        eprintln!(
                            "bridge: detached mount for {command_id} could not be unmounted: {error}"
                        );
                    }
                }
            });
        if spawned.is_err() {
            eprintln!("bridge: detached mount for {command_id} could not be reaped");
        }
    }
}

pub(super) enum Settled {
    /// It ended now: what it was, for the command's report.
    Ended(String),
    /// Its end could not finish this tick (its final checkpoint failed): it
    Ending(String),
    /// Its end waits for its kill, off the loop ([`Bridge::kill`]): the
    Pending,
}

pub(super) enum Handled {
    /// It finished, with this outcome.
    Finished(Outcome),
    /// It stays unfinished and is claimed again after this command's own
    Waiting { retry: Duration },
}
