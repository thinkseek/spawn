//! A session's setup: its engine settings, its branch, its name, its

use super::active::Active;
use super::config::ModelRelay;
use super::report::TickReport;
use super::state::Bridge;
use super::steps_state::Typing;
use crate::command::{Claimed, Outcome};
use crate::driver::{AgentDriver, driver_or_default};
use crate::event::{EndCause, EventKind, Fork, LaunchSummary, ModelProfile, Source};
use crate::id::{BranchName, SessionId, WorkspaceId};
use crate::port::{Branch, StoreError};

impl Bridge {
    pub(super) fn engine_settings(
        &self,
        claimed: &Claimed,
        model: ModelProfile,
        report: &mut TickReport,
    ) -> Result<(Option<ModelRelay>, Option<String>, LaunchSummary), String> {
        let relay = self.config.model_relay.as_ref();
        let reachable = relay.filter(|relay| relay.reachable());
        let config_dir = self.claude_config_dir(&claimed.session_id);
        let settings = |relay: Option<&ModelRelay>| {
            let summary = LaunchSummary {
                relay_url: relay.and_then(|relay| LaunchSummary::relay_origin(&relay.url)),
                model: relay
                    .and_then(|relay| relay.main_model(model))
                    .map(str::to_string),
                small_model: relay.map(|relay| relay.small_model.clone()),
                config_dir: config_dir.clone(),
            };
            (relay.cloned(), config_dir.clone(), summary)
        };
        match (model, relay, reachable) {
            (_, _, Some(relay)) => Ok(settings(Some(relay))),
            (ModelProfile::Default, Some(relay), None) => {
                report.warnings.push(format!(
                    "{}: model relay {} unreachable; the default profile runs on Claude Code's \
                     own settings",
                    claimed.session_id,
                    LaunchSummary::relay_origin(&relay.url)
                        .unwrap_or_else(|| "(address withheld)".to_string())
                ));
                Ok(settings(None))
            }
            (ModelProfile::Default, None, None) => Ok(settings(None)),
            (ModelProfile::Cheap, Some(relay), None) => Err(format!(
                "the cheap profile needs the model relay, and {} is unreachable",
                LaunchSummary::relay_origin(&relay.url)
                    .unwrap_or_else(|| "(address withheld)".to_string())
            )),
            (ModelProfile::Cheap, None, None) => Err(
                "the cheap profile needs the model relay, and none is configured \
                 (SPAWN_MODEL_RELAY)"
                    .to_string(),
            ),
        }
    }

    pub(super) fn abandon(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        why: String,
        discard: bool,
    ) -> Result<Outcome, StoreError> {
        let mut report = TickReport::default();
        let mut ending = active.clone();
        ending.follow.evidence = Some(format!("its start failed: {why}"));
        let ended = self.end(
            &claimed.agent_id,
            &claimed.session_id,
            &mut ending,
            (EndCause::Lost, None, None),
            discard,
            &mut report,
        )?;
        if !ended {
            self.catch_up()?;
            if let Some(held) = self
                .sessions
                .get_mut(&claimed.session_id)
                .and_then(|view| view.active.as_mut())
                .filter(|held| held.execution_id == ending.execution_id)
            {
                held.reported_end = ending.reported_end;
                held.follow.end_failures = ending.follow.end_failures;
                held.follow.end_tried_at = ending.follow.end_tried_at;
                held.follow.kill_failed_at = ending.follow.kill_failed_at;
                held.follow.end_error.clone_from(&ending.follow.end_error);
                held.follow.killing.clone_from(&ending.follow.killing);
                held.follow.evidence = ending.follow.evidence;
            }
        }
        self.stray_notes.append(&mut report.notes);
        report.warnings.insert(0, why);
        Ok(Outcome::Failed(report.warnings.join("; ")))
    }

    pub(super) fn never_typed(
        &mut self,
        claimed: &Claimed,
        active: &Active,
    ) -> Result<bool, StoreError> {
        self.catch_up()?;
        Ok(matches!(
            self.typing_of(claimed, &active.execution_id),
            Typing::Due
        ))
    }

    pub(super) fn ensure_branch(
        &self,
        claimed: &Claimed,
        branch: &BranchName,
        from: Option<&str>,
        report: &mut TickReport,
    ) -> Result<Option<Fork>, String> {
        let fork = match self.workspaces.ensure_branch(branch, from) {
            Ok(Branch::Created(fork)) => Some(fork),
            Ok(Branch::Existing) => None,
            Err(error) => return Err(format!("ensure branch {branch}: {error}")),
        };
        if let Some(from) = from
            && fork.as_ref().is_none_or(|fork| fork.from != from)
        {
            report.warnings.push(format!(
                "{}: branch {branch} exists; from {from} ignored",
                claimed.session_id
            ));
        }
        Ok(fork)
    }

    pub(super) fn name_session(
        &mut self,
        claimed: &Claimed,
        native: Option<&str>,
        active: &Active,
    ) -> Result<Option<String>, StoreError> {
        if native.is_some() {
            return Ok(None);
        }
        let Some(id) = active.driver.new_session_id(&active.execution_id) else {
            return Ok(None);
        };
        let home = self.config.home_of(active.driver);
        let transcript_ws = self.effective_transcript_workspace(active.driver, &active.workspace);
        self.append(
            &claimed.agent_id,
            &claimed.session_id,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:native", active.execution_id)),
            EventKind::NativeSessionStarted {
                engine: active.driver.id().to_string(),
                native_session_id: id.clone(),
                transcript_path: Some(active.driver.transcript_path(&home, &transcript_ws, &id)),
                engine_version: None,
            },
        )?;
        self.catch_up()?;
        Ok(Some(id))
    }

    pub(super) fn transcript_of(
        &self,
        driver: &dyn AgentDriver,
        workspace: &WorkspaceId,
        worker_id: Option<&str>,
        native: &str,
    ) -> String {
        let transcript_ws = self.effective_transcript_workspace(driver, workspace);
        driver.transcript_path_for(
            &self.config.home_of(driver),
            &transcript_ws,
            worker_id,
            native,
        )
    }

    pub(super) fn session_driver(&self, session: &SessionId) -> &'static dyn AgentDriver {
        driver_or_default(
            self.sessions
                .get(session)
                .map_or(crate::driver::DEFAULT, |view| view.engine.as_str()),
        )
    }

    pub(super) fn claude_config_dir(&self, session: &SessionId) -> Option<String> {
        let overrides = self
            .config
            .session_environment
            .iter()
            .filter(|(known, _)| known == session.as_str())
            .flat_map(|(_, overrides)| overrides.iter());
        self.config
            .environment
            .iter()
            .chain(overrides)
            .filter(|(name, _)| name == "CLAUDE_CONFIG_DIR")
            .map(|(_, dir)| dir.clone())
            .next_back()
            .filter(|dir| !dir.is_empty())
    }
}
