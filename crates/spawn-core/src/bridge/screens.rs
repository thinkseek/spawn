//! When a pane is captured and how its screen is recorded.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use super::active::{Active, Wanted};
use super::pane::{Merged, merge_witness};
use super::prompt_state::CapturedScreen;
use super::state::Bridge;
use crate::event::{EventKind, Source};
use crate::id::{AgentId, ExecutionId, SessionId, TerminalName, WorkspaceId};
use crate::port::{Runner, ServerSeen, StoreError, TerminalError};
use crate::screen::{ScreenState, TAIL_LINES};

impl Bridge {
    pub(super) fn looked_at(&self, session: &SessionId, active: &Active) -> bool {
        self.config.watch.is_none()
            || active.reported_end.is_some()
            || active.unmounting
            || active.checkpoint.is_some()
            || active.follow.stale.is_some()
            || active.follow.end_failures > 0
            || active.follow.watch.is_polling()
            || active.follow.watch.is_dirty()
            || self.due_to_read(active)
            || self.in_flight(session)
            || !matches!(self.screen_wanted(session, active), Wanted::Nothing)
            || self.runners.as_ref().is_some_and(|runners| {
                !matches!(runners.get(&active.terminal()), Some(Runner::Running))
            })
    }

    pub(super) fn fleet_runners(&self) -> Option<HashMap<TerminalName, Runner>> {
        self.config.watch.as_ref()?;
        let terminals: Vec<(TerminalName, WorkspaceId)> = self
            .sessions
            .iter()
            .filter(|(session, _)| self.config.shard.owns_session(session))
            .filter_map(|(_, view)| view.active.as_ref())
            .map(|active| (active.terminal(), active.workspace.clone()))
            .collect();
        if terminals.is_empty() {
            return Some(HashMap::new());
        }
        if let Ok(states) = self.terminals.runners(&terminals) {
            Some(states.into_iter().collect())
        } else {
            self.lookup_failed.store(true, Ordering::SeqCst);
            None
        }
    }

    pub(super) fn ask_runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Runner, TerminalError> {
        let answer = self.terminals.runner(terminal, workspace);
        if answer.is_err() {
            self.lookup_failed.store(true, Ordering::SeqCst);
        }
        answer
    }

    fn in_flight(&self, session: &SessionId) -> bool {
        self.held
            .values()
            .any(|claimed| &claimed.session_id == session)
    }

    fn prompting_execution(&self, execution: &ExecutionId) -> bool {
        self.prompting
            .keys()
            .any(|id| ExecutionId::for_command(*id) == *execution)
    }

    fn screen_wanted(&self, session: &SessionId, active: &Active) -> Wanted {
        if self.prompting_execution(&active.execution_id) {
            return Wanted::Nothing;
        }
        let follow = &active.follow;
        if self.config.watch.is_none() || follow.watch.is_polling() || self.in_flight(session) {
            return Wanted::Now;
        }
        if follow.capture_retry == super::follow::CaptureRetry::NextPass {
            return Wanted::Now;
        }
        let now = self.clock.now().0;
        if let Some(ended) = follow.settling {
            let bound = i64::try_from(self.config.screen_refresh.as_millis()).unwrap_or(i64::MAX);
            if now.saturating_sub(ended) < bound {
                return Wanted::Now;
            }
        }
        if let Some(grown) = follow.unread_since {
            let quiet = i64::try_from(self.config.screen_quiet.as_millis()).unwrap_or(i64::MAX);
            return if now.saturating_sub(grown) >= quiet {
                Wanted::Now
            } else {
                Wanted::Nothing
            };
        }
        let Some(last) = follow.last_capture else {
            return Wanted::Now;
        };
        let refresh = i64::try_from(self.config.screen_refresh.as_millis()).unwrap_or(i64::MAX);
        if now.saturating_sub(last) >= refresh {
            Wanted::Backstop
        } else {
            Wanted::Nothing
        }
    }

    fn capture_due(&self, session: &SessionId, active: &Active) -> bool {
        match self.screen_wanted(session, active) {
            Wanted::Now => true,
            Wanted::Nothing => false,
            Wanted::Backstop => {
                let taken = self
                    .backstops
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                taken < self.config.backstops_per_pass
            }
        }
    }

    pub(super) fn record_version(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: &str,
        active: &mut Active,
        path: &str,
        version: String,
    ) -> Result<(), StoreError> {
        active.follow.version = Some(version.clone());
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Claude,
            Some(format!("{}:engine_version", active.execution_id)),
            EventKind::NativeSessionStarted {
                engine: active.driver.id().to_string(),
                native_session_id: native.to_string(),
                transcript_path: Some(path.to_string()),
                engine_version: Some(version),
            },
        )
    }

    pub(super) fn capture_screen(&self, active: &Active) -> Result<CapturedScreen, TerminalError> {
        let terminal = active.terminal();
        if let Some(snapshot) = self
            .terminals
            .capture_snapshot(&terminal, &active.workspace)?
        {
            return Ok(CapturedScreen {
                pane: snapshot.plain_text(),
                snapshot: Some(snapshot),
            });
        }
        let pane = self
            .terminals
            .capture_tail(&terminal, &active.workspace, TAIL_LINES)?;
        Ok(CapturedScreen {
            pane,
            snapshot: None,
        })
    }

    pub(super) fn follow_screen(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
    ) -> Result<(), StoreError> {
        if !self.capture_due(session, active) {
            return Ok(());
        }
        let Ok(captured) = self.capture_screen(active) else {
            active.follow.capture_retry = super::follow::CaptureRetry::from_retry(
                self.config.watch.is_some() && !active.follow.watch.is_polling(),
            );
            return Ok(());
        };
        let now = self.clock.now().0;
        active.follow.last_capture = Some(now);
        active.follow.unread_since = None;
        let mut reading = active.driver.read_screen(&captured.pane);
        let (witness, from_stream) = if active.driver.id() == crate::driver::DEFAULT {
            (None, false)
        } else if let Some(stream) = self
            .terminals
            .agent(&active.terminal(), &active.workspace)
            .ok()
            .flatten()
        {
            (Some(stream), true)
        } else if let Some(snap) = captured
            .snapshot
            .as_ref()
            .filter(|snap| snap.agent().is_some())
        {
            (Some(snap.to_agent_reading()), false)
        } else {
            (None, false)
        };
        let mut agreed = false;
        if let Some(witness) = &witness {
            match merge_witness(active.driver, witness, &reading) {
                Merged::Agrees(state, evidence) => {
                    reading.state = state;
                    reading.evidence = evidence;
                    agreed = true;
                }
                Merged::Own => {}
                Merged::Gone => active.follow.watch.mark_dirty(),
                Merged::Foreign => {
                    active.follow.seen = None;
                    active.follow.capture_retry = super::follow::CaptureRetry::NextPass;
                    return Ok(());
                }
            }
        }
        if reading.state.accepts_input() {
            active.follow.settling = None;
        }
        let confirmed = agreed || active.follow.seen == Some(reading.state);
        active.follow.seen = Some(reading.state);
        let due = match active.follow.screen {
            None => true,
            Some((state, _)) if state != reading.state => true,
            Some((state, at)) => {
                state == ScreenState::Busy
                    && now.saturating_sub(at)
                        >= i64::try_from(self.config.screen_refresh.as_millis()).unwrap_or(i64::MAX)
            }
        };
        let record = due && confirmed && reading.state != ScreenState::Unknown;
        active.follow.capture_retry = super::follow::CaptureRetry::from_retry(due && !record);
        if !record {
            return Ok(());
        }
        let changed = active
            .follow
            .screen
            .is_none_or(|(state, _)| state != reading.state);
        let key = match (&witness, from_stream) {
            (Some(witness), true) if changed && active.follow.keyed_seq != Some(witness.seq) => {
                match self.terminals.server() {
                    ServerSeen::Answers(Some(server)) => {
                        active.follow.keyed_seq = Some(witness.seq);
                        Some(format!(
                            "{}:hs:{}.{}:{}",
                            active.execution_id, server.pid, server.started_at_ms, witness.seq
                        ))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        active.follow.screen = Some((reading.state, now));
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            key,
            EventKind::ScreenObserved {
                state: reading.state,
                evidence: reading.evidence,
            },
        )?;
        Ok(())
    }
}
