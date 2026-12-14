//! Folding the log into the session views, and acting on a pass.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use super::active::Active;
use super::config::END_ATTEMPTS;
use super::files::ended;
use super::follow::Binding;
use super::input_rules::fold_screen;
use super::prefetch::{FollowedRead, PrecommitOwner, PrefetchedPass, RunningSession};
use super::report::TickReport;
use super::state::Bridge;
use super::view::{SessionView, fold_checkpoint_state, launched_label};
use crate::driver::SessionBinding;
use crate::event::{CheckpointReason, EventKind, EventRecord, NewEvent, Source};
use crate::id::{SessionId, WorkspaceId};
use crate::port::StoreError;
use crate::transcripts;

impl Bridge {
    pub(super) fn fold_finished_command(&mut self, event: &NewEvent) {
        let EventKind::CommandFinished { command_id, .. } = &event.kind else {
            return;
        };
        self.held.remove(command_id);
        self.prepared.remove(command_id);
        self.prompting.remove(command_id);
        if let Some(pending) = self.mounting.get_mut(command_id) {
            pending.cancel();
        }
    }

    fn fold_non_session(&mut self, record: &EventRecord) -> bool {
        self.fold_finished_command(&record.event);
        if let EventKind::ControlRecorded { record: ctl } = &record.event.kind
            && ctl.get("type").and_then(|v| v.as_str()) == Some("execution.cleared")
            && let Some(sid_str) = ctl.get("session_id").and_then(|v| v.as_str())
            && let Ok(sid) = SessionId::new(sid_str)
        {
            self.liveness_recoveries.insert(sid, record.recorded_at.0);
        }
        record.event.kind.is_control()
    }

    pub(super) fn fold(&mut self, record: &EventRecord) {
        if self.fold_non_session(record) {
            return;
        }
        let event = &record.event;
        let view = self
            .sessions
            .entry(event.session_id.clone())
            .or_insert_with(|| SessionView::from_event(event));
        // Every Claude transcript event the log already holds is a key the
        // follow replay must treat as seen: a restarted Bridge reads the
        // transcript from offset 0 and would otherwise append each recorded
        // event again (the log dedupes by key, but the serial append round
        // trips over a WAN can take minutes) and re-run its turn checkpoints.
        if event.source == Source::Claude
            && let Some(key) = event.source_event_id.as_deref()
        {
            view.seen_claude_events.insert(key.to_string());
        }
        view.fold_branch(record);
        view.fold_steps(record);
        view.fold_progress(record);
        view.transcript_read |= transcripts::read_from_transcript(event);
        let current = view
            .active
            .as_ref()
            .is_some_and(|active| event.execution_id.as_ref() == Some(&active.execution_id));
        match &event.kind {
            EventKind::ExecutionStarted {
                engine,
                workspace,
                model,
                launch,
                ..
            } => {
                view.model = *model;
                view.engine.clone_from(engine);
                view.model_label = launched_label(engine, launch.as_ref());
                // As the store names it now: a record from before the root
                // was resolved names the same directory.
                let workspace = self.workspaces.canonical(workspace);
                if let Some(mut active) = Active::started(record, workspace) {
                    // What a fresh start of this Bridge's own listed before
                    // its launch; a restart has no such list.
                    active.preexisting_natives = self
                        .preexisting
                        .remove(&active.execution_id)
                        .unwrap_or_default();
                    view.active = Some(active);
                }
            }
            // After a restart, the last recorded screen. The Bridge's own
            // readings keep its own clock, which the refresh is timed by.
            EventKind::ScreenObserved { state, .. } if current => {
                if let Some(active) = view.active.as_mut() {
                    fold_screen(active, *state, record);
                }
            }
            EventKind::ExecutionEnded { .. } if current && event.source == Source::Bridge => {
                if let Some(active) = view.active.take() {
                    let archives = (self.transcripts.is_some()
                        && self.config.shard.owns_session(&event.session_id))
                    .then_some(&self.ended_archives);
                    let watch = self.config.watch.as_deref();
                    ended(watch, archives, view, &event.session_id, &active);
                }
            }
            // An exit report of an old runner (engine-sourced; runners now
            // write SPAWN_EXIT_FILE): only old logs hold one.
            EventKind::ExecutionEnded {
                cause,
                exit_code,
                signal,
                ..
            } if current => {
                if let Some(active) = view.active.as_mut() {
                    active.reported_end = Some((*cause, *exit_code, *signal));
                }
            }
            // A recovered end goes straight to the unmount.
            EventKind::ExecutionUnmounting {} if current => {
                if let Some(active) = view.active.as_mut() {
                    active.unmounting = true;
                }
            }
            // A stalled end stays due after a restart, slow from the start.
            EventKind::ExecutionEndStalled {
                cause, exit_code, ..
            } if current => {
                if let Some(active) = view.active.as_mut() {
                    active.reported_end = Some((*cause, *exit_code, None));
                    active.follow.end_failures = active.follow.end_failures.max(END_ATTEMPTS);
                }
            }
            EventKind::NativeSessionStarted {
                native_session_id, ..
            } => {
                if view.native.as_ref() != Some(native_session_id) {
                    view.transcript_read = false;
                }
                view.native = Some(native_session_id.clone());
                view.natives.insert(native_session_id.clone());
                if current && let Some(active) = view.active.as_mut() {
                    active.follow.recorded_binding();
                }
            }
            // A merge of main is no checkpoint of the agent's work: one
            // still due stays due. Nor is a commit of an earlier execution.
            // Checkpoints are the current execution's own: an event of an
            // earlier one that reaches the log late (or one with no
            // execution) asks for none.
            _ if current => fold_checkpoint_state(view, &event.kind),
            _ => {}
        }
    }

    // One pass's per-session watch/read/parse/precommit orchestration; the
    // arms are the existing read and commit paths, kept in one loop.
    #[allow(clippy::too_many_lines)]
    pub(super) fn prefetch_and_precommit(
        &self,
        running: &mut [RunningSession],
        report: &mut TickReport,
    ) -> PrefetchedPass {
        let mut registered: HashSet<SessionId> = HashSet::new();
        let mut reads: HashMap<SessionId, FollowedRead> = HashMap::new();
        let mut parsed: HashMap<SessionId, super::output::ParsedFollowed> = HashMap::new();
        let mut commit_jobs: Vec<(SessionId, WorkspaceId, String)> = Vec::new();
        for item in running {
            if self.has_unrecorded_commits(&item.session) {
                continue;
            }
            let can_prefetch = item.active.driver.traits().session != SessionBinding::Reported
                || !matches!(item.active.follow.binding, Binding::Unbound);
            let mut has_ends_turn = false;
            if can_prefetch {
                let bound_native = match &item.active.follow.binding {
                    Binding::Bound(Some(bound)) => Some(bound.clone()),
                    _ => item.native.clone(),
                };
                self.register_watch(
                    &item.agent_id,
                    &item.session,
                    bound_native.as_deref(),
                    &mut item.active,
                    report,
                );
                registered.insert(item.session.clone());
                let watched = self.config.watch.is_some() && !item.active.follow.watch.is_polling();
                let should_read = !(watched
                    && !item.active.follow.watch.is_dirty()
                    && !self.due_to_read(&item.active));
                if should_read && let Some(native) = bound_native.as_deref() {
                    item.active.follow.reading(native);
                    let path = self.transcript_of(
                        item.active.driver,
                        &item.active.workspace,
                        Some(item.agent_id.as_str()),
                        native,
                    );
                    let read_res =
                        self.read_followed(&item.session, &path, &mut item.active, report);
                    if let Ok(Some((bytes, _))) = &read_res
                        && let Some(chunk) = Self::parse_followed_bytes(
                            item.active.driver,
                            &item.active.follow.cursor,
                            bytes,
                        )
                    {
                        // A turn end whose event key the log already folded
                        // (the restart replay from offset 0) must not trigger
                        // a wasteful workspace precommit: its checkpoint was
                        // recorded by the Bridge that first ingested it.
                        let seen = self
                            .sessions
                            .get(&item.session)
                            .map(|view| &view.seen_claude_events);
                        has_ends_turn = super::output::chunk_has_unseen_turn_stop(&chunk, seen);
                        parsed.insert(item.session.clone(), chunk);
                    }
                    reads.insert(item.session.clone(), read_res);
                }
            }
            if !item.active.unmounting
                && (has_ends_turn
                    || (item.active.checkpoint.is_some() && item.active.reported_end.is_none()))
            {
                commit_jobs.push((
                    item.session.clone(),
                    item.active.workspace.clone(),
                    format!("spawn checkpoint {}", item.active.execution_id),
                ));
            }
        }
        let precommitted = if commit_jobs.len() >= 2 {
            let workers = commit_jobs
                .len()
                .min(self.config.max_concurrent_checkpoints.max(1));
            let workspaces = &self.workspaces;
            let next = std::sync::atomic::AtomicUsize::new(0);
            let results = std::sync::Mutex::new(HashMap::with_capacity(commit_jobs.len()));
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            let Some((session, workspace, message)) = commit_jobs.get(idx) else {
                                break;
                            };
                            let outcome = workspaces.commit(workspace, message);
                            results
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(session.clone(), outcome);
                        }
                    });
                }
            });
            results
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        } else {
            HashMap::new()
        };
        PrefetchedPass {
            registered,
            reads,
            parsed,
            precommitted,
        }
    }

    pub(super) fn act(&mut self, report: &mut TickReport) -> Result<(), StoreError> {
        self.backstops.store(0, std::sync::atomic::Ordering::SeqCst);
        self.pass_started = self.clock.now().0;
        // Sessions with no running execution have no `advance` to do it.
        self.flush_unrecorded(report)?;
        let mut running: Vec<RunningSession> = self
            .sessions
            .iter()
            .filter(|(session, _)| self.config.shard.owns_session(session))
            .filter_map(|(session, view)| {
                let active = view.active.clone()?;
                Some(RunningSession {
                    session: session.clone(),
                    agent_id: view.agent_id.clone(),
                    native: view.native.clone(),
                    active,
                })
            })
            .collect();
        let mut prefetched = self.prefetch_and_precommit(&mut running, report);
        let owners: HashMap<SessionId, PrecommitOwner> = running
            .iter()
            .filter(|item| prefetched.precommitted.contains_key(&item.session))
            .map(|item| {
                let owner = PrecommitOwner {
                    agent_id: item.agent_id.clone(),
                    execution: item.active.execution_id.clone(),
                    reason: item
                        .active
                        .checkpoint
                        .unwrap_or(CheckpointReason::TurnStopped),
                };
                (item.session.clone(), owner)
            })
            .collect();
        let advanced = self.advance_running(running, &mut prefetched, report);
        // Whether the pass went through or stopped early, no precommit's
        // record is dropped with the map.
        self.keep_unconsumed_precommits(std::mem::take(&mut prefetched.precommitted), owners);
        let ended_now = advanced?;
        if !ended_now.is_empty() {
            // What waited for a turn of an execution that ended is never
            // typed: failed now, with how the execution ended.
            self.catch_up()?;
            for (session, execution) in ended_now {
                let cause = self
                    .sessions
                    .get(&session)
                    .and_then(|view| view.inputs.ended.get(&execution).copied());
                self.fail_waiting(&session, cause)?;
            }
        }
        self.archive_ended(report)?;
        Ok(())
    }
}
