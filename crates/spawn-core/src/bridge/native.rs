//! Binding an execution to its engine's native session.

use std::collections::HashSet;

use super::active::Active;
use super::follow::{Binding, SCAN_INTERVAL_MS, typed_since};
use super::stamps::BIND_SKEW_MS;
use super::state::Bridge;
use crate::driver::{SessionBinding, plain_session_id};
use crate::event::{EventKind, Source};
use crate::id::{AgentId, CommandId, SessionId};
use crate::port::StoreError;

impl Bridge {
    /// The native session whose transcript the execution writes, when it is
    /// known: the session's, for an engine the Bridge names the session of
    /// (or a resume); for an engine that names its own
    /// ([`SessionBinding::Reported`]) only once this execution's is bound
    /// ([`Self::bind_reported`]), never the session's last one, which is an
    /// earlier execution's.
    pub(super) fn native_of(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        native: Option<&str>,
        active: &mut Active,
        newly_bound: &mut HashSet<String>,
    ) -> Result<Option<String>, StoreError> {
        if active.driver.traits().session != SessionBinding::Reported {
            return Ok(native.map(str::to_string));
        }
        match &active.follow.binding {
            Binding::Bound(bound) => Ok(bound.clone().or_else(|| native.map(str::to_string))),
            Binding::Unbound => self.bind_reported(agent_id, session, active, newly_bound),
        }
    }

    /// Bind the native session an engine named itself
    /// ([`SessionBinding::Reported`]): its transcript is there below the
    /// engine's home, and a prompt in it holds the marker of a command Spawn
    /// typed into this session (its `typing` step is this session's) for
    /// this execution or later (its start or after).
    ///
    /// The candidate sessions are, first, the one the host reports for the
    /// execution's own pane ([`TerminalHost::agent`](crate::port::TerminalHost::agent)) as the engine's own
    /// agent's (`agent` is the driver's id); then, when the host reports
    /// none (or the one it reports is not this execution's) and something
    /// was typed into this execution, the conversations below the engine's
    /// home ([`AgentDriver::session_scan_dir`](crate::driver::AgentDriver::session_scan_dir), [`TerminalHost::list_dirs`](crate::port::TerminalHost::list_dirs),
    /// newest first). That fallback is what binds agy inside its filesystem
    /// view, where its hooks (`~/.gemini/config/hooks.json`) and the host's
    /// socket stay masked, so it never reports a session to the host. A
    /// pane the host says runs another agent binds nothing.
    ///
    /// The marker is the proof, whichever way a candidate came: a session
    /// reported for the pane by anything else (`pane.report_agent_session`
    /// is open to any client of the server), or a conversation directory
    /// another execution or anything else made, whose transcript quotes
    /// another session's marker, or one never typed, is never bound. Then
    /// `session.native_started` is recorded, and the transcript is read from
    /// its start. Until then nothing is bound, and asked again next pass.
    ///
    /// A marker is only a store-local command id, so another store's or an
    /// older run's conversation in the same shared home may quote the same
    /// one (D1). Three guards keep those out: the prompt that holds the
    /// marker must be no older than the execution's `execution.started`
    /// (its `created_at`, less [`BIND_SKEW_MS`]; missing or unreadable
    /// binds nothing); a conversation that was below the home before a
    /// fresh start launched the engine ([`Active::preexisting_natives`]) is
    /// never scanned into; and a native session any execution in the store
    /// was already bound to is never bound again.
    fn is_native_bound(&self, native: &str, newly_bound: &HashSet<String>) -> bool {
        newly_bound.contains(native)
            || self.sessions.values().any(|view| {
                view.natives.contains(native)
                    || view.active.as_ref().is_some_and(|active| {
                        matches!(&active.follow.binding, Binding::Bound(Some(bound)) if bound == native)
                    })
            })
    }

    fn record_native_session(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        native: String,
        path: String,
        newly_bound: &mut HashSet<String>,
    ) -> Result<String, StoreError> {
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:native", active.execution_id)),
            EventKind::NativeSessionStarted {
                engine: active.driver.id().to_string(),
                native_session_id: native.clone(),
                transcript_path: Some(path),
                engine_version: None,
            },
        )?;
        newly_bound.insert(native.clone());
        active.follow.binding = Binding::Bound(Some(native.clone()));
        active.follow.offset = 0;
        active.follow.tail.clear();
        active.follow.watch.mark_dirty();
        Ok(native)
    }

    pub(super) fn bind_reported(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        newly_bound: &mut HashSet<String>,
    ) -> Result<Option<String>, StoreError> {
        let Ok(reading) = self.terminals.agent(&active.terminal(), &active.workspace) else {
            return Ok(None);
        };
        if reading
            .as_ref()
            .and_then(|reading| reading.agent.as_deref())
            .is_some_and(|agent| agent != active.driver.id())
        {
            return Ok(None);
        }
        let reported = reading
            .filter(|reading| reading.agent.as_deref() == Some(active.driver.id()))
            .and_then(|reading| reading.session)
            .filter(|native| plain_session_id(native));
        let first = active
            .execution_id
            .as_str()
            .strip_prefix("exec_")
            .and_then(|command| command.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        let view = self.sessions.get(session);
        let ours = |command: &CommandId| {
            command.0 >= first
                && view.is_some_and(|view| {
                    view.steps
                        .get(command)
                        .is_some_and(|steps| steps.typing.typing_at().is_some())
                })
        };
        let driver = active.driver;
        let workspace = active.workspace.clone();
        let home = self.config.home_of(driver);
        let worker_id = Some(agent_id.as_str());
        let scan_dir = driver.session_scan_dir_for(&home, worker_id);
        let root_base = scan_dir
            .as_deref()
            .unwrap_or(home.sessions.as_str())
            .trim_end_matches('/');
        let root = if root_base.is_empty() {
            "/".to_string()
        } else {
            format!("{root_base}/")
        };
        let not_before = active.started_at.saturating_sub(BIND_SKEW_MS);
        let transcript_ws = self.effective_transcript_workspace(driver, &workspace);
        let proven = |native: &str| -> Option<String> {
            if self.is_native_bound(native, newly_bound) {
                return None;
            }
            let path = driver.transcript_path_for(&home, &transcript_ws, worker_id, native);
            if !path.starts_with(&root) {
                return None;
            }
            let Ok(Some(bytes)) = self.terminals.read_from(&workspace, &path, 0) else {
                return None;
            };
            typed_since(&bytes, not_before, &ours).then_some(path)
        };
        let mut bound = reported
            .as_deref()
            .and_then(|native| proven(native).map(|path| (native.to_string(), path)));
        let now = self.clock.now().0;
        if bound.is_none()
            && let Some(dir) = scan_dir
            && view.is_some_and(|view| {
                view.steps.iter().any(|(command, steps)| {
                    command.0 >= first && steps.typing.typing_at().is_some()
                })
            })
            && active
                .follow
                .scanned_at
                .is_none_or(|at| now.saturating_sub(at) >= SCAN_INTERVAL_MS)
            && let Ok(names) = self.terminals.list_dirs_up_to(
                &workspace,
                &dir,
                self.config.session_scan_limit.max(1),
            )
        {
            active.follow.scanned_at = Some(now);
            bound = names
                .iter()
                .filter(|native| plain_session_id(native))
                .filter(|native| reported.as_deref() != Some(native.as_str()))
                .filter(|native| !active.preexisting_natives.contains(native.as_str()))
                .take(self.config.session_scan_limit.max(1))
                .find_map(|native| proven(native).map(|path| (native.clone(), path)));
        }
        let Some((native, path)) = bound else {
            return Ok(None);
        };
        self.record_native_session(agent_id, session, active, native, path, newly_bound)
            .map(Some)
    }
}
