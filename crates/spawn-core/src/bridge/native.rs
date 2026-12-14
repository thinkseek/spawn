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
