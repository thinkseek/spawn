//! Advancing a running execution: its exit status and whether it still
//! runs.

use std::collections::HashSet;

use super::active::{Active, Ending};
use super::files::{exit_file, signal_file};
use super::prefetch::{AdvancePrefetch, FollowPrefetch, PrefetchedPass, RunningSession};
use super::report::TickReport;
use super::state::Bridge;
use crate::event::EndCause;
use crate::id::{AgentId, ExecutionId, SessionId, TerminalName};
use crate::port::{Runner, StoreError, TerminalError};

impl Bridge {
    /// [`Self::advance`] every running session of this pass, in turn, with
    /// what [`Self::prefetch_and_precommit`] read and committed for it.
    /// Returns the executions that ended. An error stops the pass at that
    /// session; the precommits of the sessions after it stay in `prefetched`.
    pub(super) fn advance_running(
        &mut self,
        running: Vec<RunningSession>,
        prefetched: &mut PrefetchedPass,
        report: &mut TickReport,
    ) -> Result<Vec<(SessionId, ExecutionId)>, StoreError> {
        let mut ended_now = Vec::new();
        let mut newly_bound: HashSet<String> = HashSet::new();
        // Terminals whose agent the host saw change (a host that detects
        // agents, Herdr): their panes are read on this pass.
        let changed: HashSet<TerminalName> = self.terminals.agent_changes().into_iter().collect();
        for RunningSession {
            session,
            agent_id,
            native,
            mut active,
        } in running
        {
            // Keys this session's ingest appends this pass; merged into the
            // view's folded set after `advance` so later passes (and the
            // write-back below) treat them as seen.
            let mut newly_seen: Vec<String> = Vec::new();
            if changed.contains(&active.terminal()) {
                active.follow.capture_retry = super::follow::CaptureRetry::NextPass;
            }
            let prefetch = AdvancePrefetch {
                register_watch: !prefetched.registered.contains(&session),
                read: prefetched.reads.remove(&session),
                parsed: prefetched.parsed.remove(&session),
                precommitted: Some(&mut prefetched.precommitted),
                newly_bound: &mut newly_bound,
                newly_seen: &mut newly_seen,
            };
            let ended = self.advance(
                &agent_id,
                &session,
                native.as_deref(),
                &mut active,
                prefetch,
                report,
            )?;
            // Merge before the ended branch too: the final drain in `advance`
            // may have appended the last transcript lines of the execution.
            if let Some(view) = self.sessions.get_mut(&session) {
                view.seen_claude_events.extend(newly_seen.drain(..));
            }
            if ended {
                // The Bridge's view of what runs changes only by folding the
                // log (the end just recorded, read back below): it never
                // drops an execution the log still holds open, which the
                // log's guard would refuse every start for while the Bridge
                // saw nothing to end.
                ended_now.push((session.clone(), active.execution_id.clone()));
                continue;
            }
            if let Some(held) = self
                .sessions
                .get_mut(&session)
                .and_then(|view| view.active.as_mut())
            {
                // Cleared by `advance` only once committed: a failed
                // checkpoint stays due and is tried again next tick.
                held.checkpoint = active.checkpoint;
                held.reported_end = active.reported_end;
                held.follow = active.follow;
            }
        }
        Ok(ended_now)
    }

    /// Record what the engine did since the last tick, commit a pending
    /// checkpoint, or end an execution whose process is gone. Returns
    /// whether the execution ended.
    ///
    /// An execution with nothing to say is left alone: its files are read
    /// when the watch says they changed, and its pane captured when a
    /// command is in flight on it, when its transcript has held still and
    /// the screen was not read since (or a reading awaits its twin), or
    /// every [`BridgeConfig::screen_refresh`](super::config::BridgeConfig::screen_refresh) as a backstop. Its terminal's
    /// liveness was already asked once for the whole fleet
    /// ([`Self::fleet_runners`]), so an idle fleet costs no call per agent
    /// per pass; a terminal found gone is looked at at once.
    pub(super) fn advance(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: Option<&str>,
        active: &mut Active,
        mut prefetch: AdvancePrefetch<'_>,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        // Nothing of this session goes into the log before its waiting
        // commit records; one that keeps failing holds up only this session.
        if !self.record_waiting_commits(session, report)? {
            return Ok(false);
        }
        let bound = self.native_of(agent_id, session, native, active, prefetch.newly_bound)?;
        let native = bound.as_deref();
        if prefetch.register_watch {
            self.register_watch(agent_id, session, native, active, report);
        }
        // The transcript and the runner's exit file share one watch key
        // (`watch_key(&active.execution_id)`), so the event this pass
        // services may be the exit file changing with no new transcript
        // bytes. `follow_output` clears `watch.dirty` on that empty read
        // (#361); snapshot the mark first so the exit-status check below
        // still runs on this same pass. The cleared mark then keeps later
        // notification-free passes quiet (no transcript read, no exit
        // check), which is what the #361 clear is for.
        let watch_dirty = active.follow.watch.is_dirty();
        self.follow_output(
            agent_id,
            session,
            native,
            active,
            FollowPrefetch {
                read: prefetch.read,
                parsed: prefetch.parsed,
                precommitted: prefetch.precommitted.as_deref_mut(),
                newly_seen: &mut *prefetch.newly_seen,
            },
            report,
        )?;
        let end = if watch_dirty || self.looked_at(session, active) {
            match active
                .reported_end
                .or_else(|| self.exit_status(session, active, report))
            {
                Some(end) => Some(end),
                // Running means a runner of the Bridge's own in the terminal,
                // not a terminal of that name: one that outlived its runner
                // (a dead pane, a shell restored after a restart) runs no
                // engine of Spawn's, and would otherwise hold the execution
                // open forever.
                None => match self.not_running(session, active, report) {
                    Ok(None) => {
                        self.follow_screen(agent_id, session, active)?;
                        None
                    }
                    Ok(Some(end)) => Some(end),
                    Err(error) => {
                        report
                            .warnings
                            .push(format!("runner {}: {error}", active.terminal()));
                        None
                    }
                },
            }
        } else {
            None
        };
        if let Some(ending) = end {
            if let Some(reason) = active.checkpoint
                && let Some(precommit) = prefetch
                    .precommitted
                    .as_mut()
                    .and_then(|map| map.remove(session))
                && self.checkpoint(agent_id, session, active, reason, Some(precommit), report)?
            {
                active.checkpoint = None;
            }
            // What the engine wrote last comes before its end.
            self.follow_output(
                agent_id,
                session,
                native,
                active,
                FollowPrefetch {
                    read: None,
                    parsed: None,
                    precommitted: None,
                    newly_seen: &mut *prefetch.newly_seen,
                },
                report,
            )?;
            self.keep_archive(agent_id, session, active, true, report)?;
            return self.end(agent_id, session, active, ending, false, report);
        }
        if let Some(reason) = active.checkpoint {
            let precommit = prefetch
                .precommitted
                .as_mut()
                .and_then(|map| map.remove(session));
            // A commit that failed was reported; the checkpoint stays due.
            if self.checkpoint(agent_id, session, active, reason, precommit, report)? {
                active.checkpoint = None;
            }
        }
        // What the engine wrote is in the archive within a pass, a running
        // turn's model calls too, not only at the turn's end.
        self.keep_archive(agent_id, session, active, true, report)?;
        if active.follow.stale.is_some() {
            return self.end(
                agent_id,
                session,
                active,
                (EndCause::Stopped, None, None),
                false,
                report,
            );
        }
        Ok(false)
    }

    /// The exit status the runner wrote when the engine exited, if it has.
    /// An unreadable file (not a regular file, a host error) is warned once
    /// and the engine counts as running: the pane's liveness still ends it.
    ///
    /// The runner writes the signal that killed the engine beside the
    /// status ([`signal_file`]): an engine the OS killed has no exit code,
    /// and without its signal a SIGKILL would read as a clean exit with
    /// none. The end's record carries it (`execution.ended`'s `signal`).
    fn exit_status(
        &self,
        session: &SessionId,
        active: &mut Active,
        report: &mut TickReport,
    ) -> Option<Ending> {
        let bytes = match self
            .terminals
            .read_from(&active.workspace, &exit_file(active), 0)
        {
            Ok(bytes) => bytes?,
            Err(error) => {
                if !active.follow.exit_warned {
                    active.follow.exit_warned = true;
                    report
                        .warnings
                        .push(format!("{session}: exit file: {error}"));
                }
                return None;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let signal = self
            .terminals
            .read_from(&active.workspace, &signal_file(active), 0)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8_lossy(&bytes).trim().parse().ok());
        Some((EndCause::Exited, text.trim().parse().ok(), signal))
    }

    /// How the execution ended when no runner of the Bridge's own runs it
    /// any more ([`TerminalHost::runner`](crate::port::TerminalHost::runner)), `None` while one does. The
    /// engine may have written its exit status and closed the pane between
    /// the read before this check and it, so the exit file is read again
    /// first: an exit is an exit. Otherwise it is lost, and what the host
    /// saw is kept for its end record (`follow.evidence`). An error says
    /// nothing about the terminal: the execution is left as it is.
    pub(super) fn not_running(
        &self,
        session: &SessionId,
        active: &mut Active,
        report: &mut TickReport,
    ) -> Result<Option<Ending>, TerminalError> {
        // The fleet's view of every runner when it is watched
        // ([`Self::fleet_runners`]), else the one terminal asked about.
        let asked = match self.runners.as_ref() {
            Some(runners) => runners.get(&active.terminal()).cloned(),
            None => Some(self.ask_runner(&active.terminal(), &active.workspace)?),
        };
        let seen = match asked {
            // The fleet's answer has no terminal of that name.
            None | Some(Runner::Gone) => format!("its terminal {} is gone", active.terminal()),
            Some(Runner::Running) => return Ok(None),
            Some(Runner::Untracked(seen)) => seen,
        };
        if let Some(end) = self.exit_status(session, active, report) {
            return Ok(Some(end));
        }
        active.follow.evidence = Some(format!("{seen}; its runner wrote no exit status"));
        Ok(Some((EndCause::Lost, None, None)))
    }
}
