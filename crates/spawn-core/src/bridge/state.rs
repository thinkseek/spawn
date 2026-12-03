//! The Bridge itself ([`Bridge`]) and its drop, which retries abandoned
//! cleanups and joins the mount workers still in flight.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::archive_state::{ArchiveEvents, EndedArchive};
use super::config::{BridgeConfig, ModelRelay};
use super::mounts::{AbandonedMount, PendingMount};
use super::prompt_state::{PreparedStart, PromptProgress};
use super::view::SessionView;
use crate::command::{Claimed, Outcome};
use crate::event::{GlobalPosition, NewEvent};
use crate::id::{AgentId, CommandId, ExecutionId, SessionId, TerminalName};
use crate::port::{
    CommandQueue, EventLog, Runner, TerminalHost, TranscriptArchive, WorkspaceStore,
};
use crate::time::Clock;

/// Agent Bridge.
pub struct Bridge {
    pub(super) log: Arc<dyn EventLog>,
    pub(super) queue: Arc<dyn CommandQueue>,
    /// Crash-released ownership of this worker, acquired by the first recover.
    pub(super) ownership: Option<Box<dyn crate::port::CommandOwnership>>,
    pub(super) workspaces: Arc<dyn WorkspaceStore>,
    pub(super) terminals: Arc<dyn TerminalHost>,
    pub(super) config: BridgeConfig,
    pub(super) cursor: GlobalPosition,
    pub(super) sessions: HashMap<SessionId, SessionView>,
    pub(super) clock: Arc<dyn Clock>,
    /// Per session, the `artifact.committed` of a commit the branch already
    /// took whose append failed: appended again first at the next tick
    /// ([`Bridge::record_commit`]).
    pub(super) unrecorded_commits: std::sync::Mutex<HashMap<SessionId, Vec<NewEvent>>>,
    /// Per session, the store's notices this Bridge already logged as a
    /// warning. Only the log: whether the agent was told is the store's
    /// record ([`WorkspaceStore::notices_told`]).
    pub(super) warned: std::sync::Mutex<HashMap<SessionId, HashSet<String>>>,
    /// Where the engines' transcripts are copied ([`crate::transcripts`]).
    pub(super) transcripts: Option<Arc<dyn TranscriptArchive>>,
    /// The credential mask every copy goes through (objective 175): without
    /// it a pass copies nothing. `None`: none is configured, copies are the
    /// transcript's bytes, as before 175.
    pub(super) archive_mask: Option<Arc<dyn crate::port::ArchiveMask>>,
    /// Run in every workspace a start or a resume mounted, before its
    /// engine is launched, and in a running execution's before an input is
    /// typed ([`Bridge::with_start_workspace_hook`]). `None`: nothing is.
    pub(super) start_hook: Option<Arc<dyn crate::port::StartWorkspaceHook>>,
    /// Ended executions whose transcripts the archive may lack, per agent
    /// and native session: copied again on every pass until the copy is
    /// made. Rebuilt after a restart from the progress records
    /// ([`Bridge::recover`]): never only in memory.
    pub(super) ended_archives: std::sync::Mutex<BTreeMap<(AgentId, String), EndedArchive>>,
    /// Per agent and native session, what the log was told of the
    /// transcript's archive state and what waits to be told (objective 179,
    /// [`Bridge::record_archive_pass`]); seeded from the log as it is folded.
    pub(super) archive_events: std::sync::Mutex<HashMap<(AgentId, String), ArchiveEvents>>,
    /// The archive events' keys made by this Bridge, for their `<n>`.
    pub(super) archive_keys: std::sync::atomic::AtomicU64,
    /// When this pass began, by the Bridge's clock: a transcript the watch
    /// says nothing of is known unchanged until then.
    pub(super) pass_started: i64,
    /// The latest claim of each command this Bridge left waiting, so that an
    /// execution's end fails its waiting inputs in the same tick. Only a
    /// shortcut: a restarted Bridge, which has none, fails them when it
    /// claims them next (the log says which wait and how the execution ended).
    pub(super) held: HashMap<CommandId, Claimed>,
    /// Backstop captures taken this pass ([`BACKSTOPS_PER_PASS`](super::config::BACKSTOPS_PER_PASS)).
    pub(super) backstops: std::sync::atomic::AtomicUsize,
    /// Whether each live terminal hosts its runner, asked once this pass
    /// ([`TerminalHost::runners`]) when the fleet's files are watched: a
    /// killed terminal is then seen on the next pass without a tmux call per
    /// agent. `None` asks each terminal when the execution is advanced.
    pub(super) runners: Option<HashMap<TerminalName, Runner>>,
    /// Start settings retained while their workspace mounts.
    pub(super) prepared: HashMap<CommandId, PreparedStart>,
    /// Prompt readiness retained per command between claims.
    pub(super) prompting: HashMap<CommandId, PromptProgress>,
    /// The conversations a fresh start found below its engine's home before
    /// the launch, until its `execution.started` is folded into the view
    /// ([`Active::preexisting_natives`](super::active::Active::preexisting_natives)).
    pub(super) preexisting: HashMap<ExecutionId, HashSet<String>>,
    /// Workspace mounts running off the Bridge thread, bounded by
    /// [`MAX_CONCURRENT_MOUNTS`](super::config::MAX_CONCURRENT_MOUNTS).
    pub(super) mounting: HashMap<CommandId, PendingMount>,
    /// Unrecorded mounts whose cleanup unmount failed, kept for retry on later
    /// passes after recording them for orphan recovery when possible.
    pub(super) abandoned_mounts: Vec<AbandonedMount>,
    /// The threads of the kills run off the loop ([`Bridge::kill`]), until
    /// they are done: a Bridge that goes away (the loop's clean exit, a
    /// Bridge built again after a store outage) waits for them on drop,
    /// up to [`KILL_DRAIN`]. A kill abandoned mid-wait is lost for good: the
    /// host reads the session's processes once, before it kills the
    /// session, so a later kill of the same terminal finds it gone and
    /// waits for nothing (rev-e on 471e29d8).
    pub(super) kill_threads: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Notes of a report the tick does not see ([`Bridge::abandon`] ends
    /// on a report of its own): given to the tick's report at the end of
    /// [`Bridge::work`].
    pub(super) stray_notes: Vec<String>,
    /// Per session, most recent liveness recovery timestamp (`execution.cleared`
    /// or succeeded `spawn-liveness` input/resume) for cooldown gating (#109).
    pub(super) liveness_recoveries: HashMap<SessionId, i64>,
    /// When this Bridge last recorded its engine check, and the executions
    /// it saw running then
    /// ([`ENGINE_CHECK_RECORD_MS`](super::config::ENGINE_CHECK_RECORD_MS)); `None` until
    /// its first since it took its name.
    pub(super) engine_check_recorded: Option<(i64, Vec<ExecutionId>)>,
    /// A runner lookup failed in this [`poll`](Self::poll) pass (the
    /// fleet's one call or one terminal's,
    /// [`ask_runner`](Self::ask_runner)): the pass saw not every engine, so
    /// it records no engine check and renews none.
    pub(super) lookup_failed: std::sync::atomic::AtomicBool,
}

impl Bridge {
    /// The model relay the engines launched from now on go through (`spawn
    /// loop`'s SIGHUP reload, at a pass boundary). An engine already
    /// running keeps the one it started with, and whether the relay
    /// answers is still asked at each launch ([`ModelRelay::reachable`]).
    ///
    /// Every unlabelled prepared start is rewritten through
    /// [`super::session_setup::launch_settings`] with the new relay —
    /// including a cheap-profile start when the relay is removed: its
    /// prepared launch is cleared to Claude Code's own settings, and its
    /// next resume recheck ([`super::starting`] via
    /// [`super::session_setup::cheap_relay_blocked`]) fails the start
    /// cleanly with the canonical "the cheap profile needs the model
    /// relay" message instead of launching through the removed endpoint.
    /// An engine told its model at launch (it runs on no relay of Claude
    /// Code's) keeps what it was prepared with.
    pub fn set_model_relay(&mut self, relay: Option<ModelRelay>) {
        for prepared in self.prepared.values_mut() {
            if prepared.model_label.is_some() {
                continue;
            }
            let (next, config_dir, launch) = super::session_setup::launch_settings(
                relay.as_ref(),
                prepared.model,
                prepared.config_dir.clone(),
            );
            prepared.relay = next;
            prepared.config_dir = config_dir;
            prepared.launch = launch;
        }
        self.config.model_relay = relay;
    }
}

/// How long a Bridge that goes away waits for its kills still under way
/// ([`Bridge::kill_threads`]): longer than a host's kill takes at its bound
/// (tmux: 5 s for the session's processes, SIGKILL, 2 s more).
const KILL_DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

impl Drop for Bridge {
    fn drop(&mut self) {
        // Retry earlier abandoned cleanups (including pending `mount_released`
        // appends) before joining current workers, after checking the log so a
        // peer Bridge's live or recorded workspace is never unmounted.
        if !self.abandoned_mounts.is_empty() {
            let caught_up = self.catch_up().is_ok();
            self.retry_abandoned_mounts(caught_up);
        }
        // No mount worker outlives the store and runtime it borrowed. Signal
        // cancellation on every pending worker up front, then join each one on
        // the Bridge thread and release any unrecorded mount unless the log
        // shows a live execution or peer owns it. Do not retry newly failed
        // mounts from `self.mounting` here so an unfinished command's freshly
        // persisted workspace stays mounted on disk for reuse.
        let mounting = std::mem::take(&mut self.mounting);
        for pending in mounting.values() {
            pending.cancel.store(true, Ordering::SeqCst);
        }
        for (command_id, pending) in mounting {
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
        let deadline = std::time::Instant::now() + KILL_DRAIN;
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

/// What [`Bridge::settle`] did with an open execution no runner runs.
pub(super) enum Settled {
    /// It ended now: what it was, for the command's report.
    Ended(String),
    /// Its end could not finish this tick (its final checkpoint failed): it
    /// stays due, and the command fails with why.
    Ending(String),
    /// Its end waits for its kill, off the loop ([`Bridge::kill`]): the
    /// command waits too, and is claimed again after
    /// [`BridgeConfig::input_wait_retry`].
    Pending,
}

/// What handling a claimed command came to.
pub(super) enum Handled {
    /// It finished, with this outcome.
    Finished(Outcome),
    /// It stays unfinished and is claimed again after this command's own
    /// retry delay. Start and Resume waits deliberately record no
    /// `CommandStep::Waiting`: they still block their session's next command.
    Waiting { retry: Duration },
}
