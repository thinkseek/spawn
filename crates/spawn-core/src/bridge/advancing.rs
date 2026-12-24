//! Advancing a running execution: its exit status and whether it still

use std::collections::HashSet;

use super::active::{Active, Ending};
use super::files::{envelope_file, exit_file, signal_file};
use super::prefetch::{AdvancePrefetch, FollowPrefetch, PrefetchedPass, RunningSession};
use super::report::TickReport;
use super::state::Bridge;
use crate::event::EndCause;
use crate::id::{AgentId, ExecutionId, SessionId, TerminalName};
use crate::port::{Runner, StoreError, TerminalError};

impl Bridge {
    pub(super) fn advance_running(
        &mut self,
        running: Vec<RunningSession>,
        prefetched: &mut PrefetchedPass,
        report: &mut TickReport,
    ) -> Result<Vec<(SessionId, ExecutionId)>, StoreError> {
        let mut ended_now = Vec::new();
        let mut newly_bound: HashSet<String> = HashSet::new();
        let changed: HashSet<TerminalName> = self.terminals.agent_changes().into_iter().collect();
        for RunningSession {
            session,
            agent_id,
            native,
            mut active,
        } in running
        {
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
            if let Some(view) = self.sessions.get_mut(&session) {
                view.seen_claude_events.extend(newly_seen.drain(..));
            }
            if ended {
                ended_now.push((session.clone(), active.execution_id.clone()));
                continue;
            }
            if let Some(held) = self
                .sessions
                .get_mut(&session)
                .and_then(|view| view.active.as_mut())
            {
                held.checkpoint = active.checkpoint;
                held.reported_end = active.reported_end;
                held.follow = active.follow;
            }
        }
        Ok(ended_now)
    }

    pub(super) fn advance(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: Option<&str>,
        active: &mut Active,
        mut prefetch: AdvancePrefetch<'_>,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        if !self.record_waiting_commits(session, report)? {
            return Ok(false);
        }
        let bound = self.native_of(agent_id, session, native, active, prefetch.newly_bound)?;
        let native = bound.as_deref();
        if prefetch.register_watch {
            self.register_watch(agent_id, session, native, active, report);
        }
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
            if self.checkpoint(agent_id, session, active, reason, precommit, report)? {
                active.checkpoint = None;
            }
        }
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
        if let Some(env_bytes) = self
            .terminals
            .read_from(&active.workspace, &envelope_file(active), 0)
            .ok()
            .flatten()
        {
            let env_text = String::from_utf8_lossy(&env_bytes).trim().to_string();
            if !env_text.is_empty() {
                active.follow.evidence = Some(env_text);
            }
        }
        Some((EndCause::Exited, text.trim().parse().ok(), signal))
    }

    pub(super) fn not_running(
        &self,
        session: &SessionId,
        active: &mut Active,
        report: &mut TickReport,
    ) -> Result<Option<Ending>, TerminalError> {
        let asked = match self.runners.as_ref() {
            Some(runners) => runners.get(&active.terminal()).cloned(),
            None => Some(self.ask_runner(&active.terminal(), &active.workspace)?),
        };
        let seen = match asked {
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
