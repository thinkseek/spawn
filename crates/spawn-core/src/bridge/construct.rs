//! Building a Bridge and the counts it reports between ticks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::config::BridgeConfig;
use super::state::Bridge;
use crate::command::CommandAction;
use crate::event::GlobalPosition;
use crate::port::{
    CommandQueue, EventLog, StoreError, TerminalHost, TranscriptArchive, WatchError, WorkspaceStore,
};
use crate::time::{Clock, SystemClock};

impl Bridge {
    /// Bridge over one store and one worker name.
    pub fn new(
        log: Arc<dyn EventLog>,
        queue: Arc<dyn CommandQueue>,
        workspaces: Arc<dyn WorkspaceStore>,
        terminals: Arc<dyn TerminalHost>,
        config: BridgeConfig,
    ) -> Self {
        Self {
            log,
            queue,
            ownership: None,
            workspaces,
            terminals,
            config,
            cursor: GlobalPosition(0),
            sessions: HashMap::new(),
            clock: Arc::new(SystemClock),
            unrecorded_commits: std::sync::Mutex::default(),
            warned: std::sync::Mutex::default(),
            transcripts: None,
            archive_mask: None,
            start_hook: None,
            ended_archives: std::sync::Mutex::default(),
            archive_events: std::sync::Mutex::default(),
            archive_keys: std::sync::atomic::AtomicU64::new(0),
            pass_started: i64::MIN,
            held: HashMap::new(),
            backstops: std::sync::atomic::AtomicUsize::new(0),
            runners: None,
            prepared: HashMap::new(),
            prompting: HashMap::new(),
            preexisting: HashMap::new(),
            mounting: HashMap::new(),
            abandoned_mounts: Vec::new(),
            kill_threads: std::sync::Mutex::new(Vec::new()),
            stray_notes: Vec::new(),
            liveness_recoveries: HashMap::new(),
            engine_check_recorded: None,
            lookup_failed: std::sync::atomic::AtomicBool::new(false),
            fold_snapshots: None,
            fold_watermarks: HashMap::new(),
            session_watermark: HashMap::new(),
            fold_flushed_watermark: HashMap::new(),
            fold_last_flush_ms: 0,
            fold_flush_interval: super::fold_snapshot::DEFAULT_FLUSH_INTERVAL,
        }
    }

    /// Copy every engine's transcript into `archive` on the passes it grew,
    /// at turn ends and execution ends, and restore a missing one from it
    /// before a resume.
    #[must_use]
    pub fn with_transcript_archive(mut self, archive: Arc<dyn TranscriptArchive>) -> Self {
        self.transcripts = Some(archive);
        self
    }

    /// Copy every transcript through the credential mask `mask` gives
    /// (objective 175): each copy takes the mask first, and without it the
    /// pass copies nothing and fails as a copy failure does (warned when it
    /// changes, tried again every pass, the progress record's `behind_ms`
    /// saying from when the archive lacks lines). A resume's restore is
    /// given it too.
    #[must_use]
    pub fn with_archive_mask(mut self, mask: Arc<dyn crate::port::ArchiveMask>) -> Self {
        self.archive_mask = Some(mask);
        self
    }

    /// Run `hook` in the workspace every start and resume mounted, after
    /// the mount and before the execution is recorded and its engine
    /// launched, and in a running execution's right before an input is
    /// typed: a start whose hook fails gives its mount up and fails, and
    /// launches nothing; an input whose hook fails fails, and types
    /// nothing.
    #[must_use]
    pub fn with_start_workspace_hook(
        mut self,
        hook: Arc<dyn crate::port::StartWorkspaceHook>,
    ) -> Self {
        self.start_hook = Some(hook);
        self
    }

    /// [`Self::with_archive_mask`] on a Bridge already built (tests).
    #[cfg(test)]
    pub(super) fn set_archive_mask(&mut self, mask: Arc<dyn crate::port::ArchiveMask>) {
        self.archive_mask = Some(mask);
    }

    /// Use `clock` for screen refreshes instead of the system clock.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Wait until an engine's watched files may have changed. `Ok(None)`
    /// means this Bridge has no watch that can wait; `Ok(Some(false))` means
    /// the timeout elapsed. Polling and reading the files stay in [`Self::poll`].
    pub fn wait_for_change(&self, timeout: Duration) -> Result<Option<bool>, WatchError> {
        match &self.config.watch {
            Some(watch) => watch.wait(timeout),
            None => Ok(None),
        }
    }

    /// Sessions the Bridge tracks.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Whether an execution's end waits for its kill, run off the loop
    /// ([`Bridge::kill`]): the end, and the stop that asked for it, finish
    /// at a later tick. A one-shot caller (`spawn tick`) ticks again until
    /// none does, so it finishes what it claimed, as the loop does over its
    /// next passes.
    pub fn ends_pending(&self) -> bool {
        // A stop or discard left waiting for its end: the end may be done
        // already (a tick's own pass reads the kill), while the command is
        // claimed again only after `input_wait_retry`.
        let stop_waits = self.held.values().any(|claimed| {
            matches!(
                claimed.action(),
                Ok(CommandAction::Stop {} | CommandAction::Discard {})
            )
        });
        stop_waits
            || self.sessions.iter().any(|(session, view)| {
                self.config.shard.owns_session(session)
                    && view
                        .active
                        .as_ref()
                        .is_some_and(|active| active.follow.killing.is_some())
            })
    }

    /// Whether a start or resume waits on an off-thread mount or on its
    /// engine's prompt readiness: a one-shot caller (`spawn tick`) ticks
    /// again until it finishes, as it does for [`Self::ends_pending`].
    pub fn starts_pending(&self) -> bool {
        self.mounting.values().any(|pending| !pending.cancelled)
            || !self.prompting.is_empty()
            || self.held.values().any(|claimed| {
                matches!(
                    claimed.action(),
                    Ok(CommandAction::Start { .. } | CommandAction::Resume { .. })
                )
            })
    }

    pub(super) fn validate_config(&self) -> Result<(), StoreError> {
        if self.config.worker.trim().is_empty() {
            return Err(StoreError::Rejected(
                "BridgeConfig::worker must not be empty".to_string(),
            ));
        }
        if self.config.max_commands_per_tick == 0 {
            return Err(StoreError::Rejected(
                "BridgeConfig::max_commands_per_tick must be at least 1".to_string(),
            ));
        }
        if self.config.backstops_per_pass == 0 {
            return Err(StoreError::Rejected(
                "BridgeConfig::backstops_per_pass must be at least 1".to_string(),
            ));
        }
        if self.config.max_concurrent_mounts == 0 {
            return Err(StoreError::Rejected(
                "BridgeConfig::max_concurrent_mounts must be at least 1".to_string(),
            ));
        }
        if self.config.max_concurrent_checkpoints == 0 {
            return Err(StoreError::Rejected(
                "BridgeConfig::max_concurrent_checkpoints must be at least 1".to_string(),
            ));
        }
        if self.config.session_scan_limit == 0 {
            return Err(StoreError::Rejected(
                "BridgeConfig::session_scan_limit must be at least 1".to_string(),
            ));
        }
        Ok(())
    }
}
