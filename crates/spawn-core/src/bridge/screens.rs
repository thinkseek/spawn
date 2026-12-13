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
    /// Whether this pass looks at the execution: reads the runner's exit
    /// status, asks whether its runner still runs, and captures its pane.
    /// An execution with nothing in flight, no pending end or checkpoint and
    /// a quiet transcript is left alone between backstops.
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
            // A terminal killed from outside, or one hosting no runner of
            // ours, is asked about on every pass: its end is due now, and
            // the fleet's answer already holds it.
            || self
                .runners
                .as_ref()
                .is_some_and(|runners| !matches!(runners.get(&active.terminal()), Some(Runner::Running)))
    }

    /// The liveness of every live execution's terminal in one call, when the
    /// fleet's files are watched ([`Self::advance`]); `None` when they are
    /// not, so each execution asks its own terminal as it is advanced.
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
        // A failing terminal server says nothing about any execution: it is
        // asked per terminal as it is advanced, as before, and the pass
        // vouches for no engine.
        if let Ok(states) = self.terminals.runners(&terminals) {
            Some(states.into_iter().collect())
        } else {
            self.lookup_failed.store(true, Ordering::SeqCst);
            None
        }
    }

    /// One terminal's runner, asked of the host. A failure marks this pass
    /// as one that did not see every engine
    /// ([`lookup_failed`](Self::lookup_failed)).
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

    /// Whether a command of this session is claimed and unfinished: the
    /// Bridge holds it waiting for its turn.
    fn in_flight(&self, session: &SessionId) -> bool {
        self.held
            .values()
            .any(|claimed| &claimed.session_id == session)
    }

    /// Whether an execution is waiting on its start or resume prompt, so
    /// [`Self::follow_screen`] leaves the pane to `type_prompt` until the
    /// initial prompt is typed.
    fn prompting_execution(&self, execution: &ExecutionId) -> bool {
        self.prompting
            .keys()
            .any(|id| ExecutionId::for_command(*id) == *execution)
    }

    /// Why this pass wants the pane read, if it does.
    fn screen_wanted(&self, session: &SessionId, active: &Active) -> Wanted {
        if self.prompting_execution(&active.execution_id) {
            return Wanted::Nothing;
        }
        let follow = &active.follow;
        // No watch: read on every pass, as before watches. A command in
        // flight reads it too: its next move waits on what the pane says.
        if self.config.watch.is_none() || follow.watch.is_polling() || self.in_flight(session) {
            return Wanted::Now;
        }
        if follow.capture_retry == super::follow::CaptureRetry::NextPass {
            return Wanted::Now;
        }
        let now = self.clock.now().0;
        // A turn ended in the transcript and the screen has not shown it
        // over yet: the engine paints the prompt a moment later, and a
        // reading that turns to the prompt decides a delivery. Read on
        // until it does, within the bound the backstop would take — a
        // screen that never settles costs no more than before watches.
        if let Some(ended) = follow.settling {
            let bound = i64::try_from(self.config.screen_refresh.as_millis()).unwrap_or(i64::MAX);
            if now.saturating_sub(ended) < bound {
                return Wanted::Now;
            }
        }
        if let Some(grown) = follow.unread_since {
            // The transcript grew: wait until it has held still long enough
            // for the screen to say what the transcript cannot (the prompt
            // is back), then read it until two readings agree.
            let quiet = i64::try_from(self.config.screen_quiet.as_millis()).unwrap_or(i64::MAX);
            return if now.saturating_sub(grown) >= quiet {
                Wanted::Now
            } else {
                Wanted::Nothing
            };
        }
        // The first look at an execution is not a backstop: nothing is
        // known about its screen yet.
        let Some(last) = follow.last_capture else {
            return Wanted::Now;
        };
        // The backstop: a screen that changes with nothing in the
        // transcript (a dialog, a crash to a shell).
        let refresh = i64::try_from(self.config.screen_refresh.as_millis()).unwrap_or(i64::MAX);
        if now.saturating_sub(last) >= refresh {
            Wanted::Backstop
        } else {
            Wanted::Nothing
        }
    }

    /// Whether the pane is captured on this pass: a change or a command in
    /// flight is read at once, a backstop only within the passes' budget, so
    /// a fleet whose screens fall due together does not spend one pass
    /// capturing them all.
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

    /// The engine's version, read from the execution's transcript: the
    /// native session is recorded again with it, once per execution.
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

    /// Captures a structured [`TuiSnapshot`](crate::tui::TuiSnapshot) when supported by the host, falling back
    /// to plain [`TerminalHost::capture_tail`](crate::port::TerminalHost::capture_tail) for hosts without snapshot support.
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

    /// Read the pane and record its state when it changes, or again after
    /// [`BridgeConfig::screen_refresh`](super::config::BridgeConfig::screen_refresh) while a turn keeps it busy.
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
            // A pane that cannot be read says nothing: the reading is due
            // again on the next pass, never read as a state (§14).
            active.follow.capture_retry = super::follow::CaptureRetry::from_retry(
                self.config.watch.is_some() && !active.follow.watch.is_polling(),
            );
            return Ok(());
        };
        let now = self.clock.now().0;
        active.follow.last_capture = Some(now);
        active.follow.unread_since = None;
        let mut reading = active.driver.read_screen(&captured.pane);
        // The host's own reading of the agent, when it has one (Herdr): a
        // second witness. Without one (tmux, in memory) nothing below
        // changes. Claude Code's screens under Herdr (its screen-reader
        // layout) are not captured yet against Herdr's claude manifest
        // (design §9.2): until they are, Claude Code goes by its own
        // readings alone, on any host, and the host is not even asked.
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
                // The engine may have exited: its exit status is read on
                // the next pass, and the screen goes by its own readings.
                Merged::Gone => active.follow.watch.mark_dirty(),
                // Another agent in the engine's pane: nothing is known.
                Merged::Foreign => {
                    active.follow.seen = None;
                    active.follow.capture_retry = super::follow::CaptureRetry::NextPass;
                    return Ok(());
                }
            }
        }
        // A reading that accepts input is the screen showing the turn over:
        // what a turn's end in the transcript was waiting for.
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
        // Unknown is never a fact, and one reading is not one either: what
        // the log cannot say now is read again next pass.
        let record = due && confirmed && reading.state != ScreenState::Unknown;
        active.follow.capture_retry = super::follow::CaptureRetry::from_retry(due && !record);
        if !record {
            return Ok(());
        }
        // Keyed by the host's reading when there is one, so a reading
        // recorded once (by a Bridge before a restart too) is recorded once;
        // a busy screen recorded again after `screen_refresh` is the same
        // reading, and goes unkeyed so it is never taken for a repeat.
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
