//! A session's setup: its engine settings, its branch, its name, its
//! transcript and its driver.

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

/// What an engine on `model` launches with behind `relay` (none: Claude
/// Code's own settings) and with `config_dir`: the relay, the directory,
/// and the summary for the record.
pub(super) fn launch_settings(
    relay: Option<&ModelRelay>,
    model: ModelProfile,
    config_dir: Option<String>,
) -> (Option<ModelRelay>, Option<String>, LaunchSummary) {
    let summary = LaunchSummary {
        relay_url: relay.and_then(|relay| LaunchSummary::relay_origin(&relay.url)),
        model: relay
            .and_then(|relay| relay.main_model(model))
            .map(str::to_string),
        small_model: relay.map(|relay| relay.small_model.clone()),
        config_dir: config_dir.clone(),
    };
    (relay.cloned(), config_dir, summary)
}

/// The canonical reason an unlabelled cheap-profile start cannot launch
/// behind `relay`: the relay's origin when one is configured (and its probe
/// failed), or the missing-relay guidance. This is a pure formatting helper
/// with NO network probe, so a caller that has already sampled reachability
/// exactly once ([`Bridge::engine_settings`]) reports the verdict from that
/// sample instead of probing a second time — a relay that recovers between
/// the two probes could otherwise make the shared helper return `None` and
/// turn the cheap arm into a panic.
pub(super) fn cheap_relay_blocked_message(relay: Option<&ModelRelay>) -> String {
    match relay {
        Some(relay) => format!(
            "the cheap profile needs the model relay, and {} is unreachable",
            LaunchSummary::relay_origin(&relay.url)
                .unwrap_or_else(|| "(address withheld)".to_string())
        ),
        None => "the cheap profile needs the model relay, and none is configured \
                 (SPAWN_MODEL_RELAY)"
            .to_string(),
    }
}

/// Why an unlabelled cheap-profile start cannot launch behind the Bridge's
/// current relay, or `None` when it can. The fresh-start path
/// ([`Bridge::engine_settings`]) and the two resume rechecks of a prepared
/// start ([`super::starting`]) share this so a relay a reload removed or
/// made unreachable fails a waiting cheap start with the exact message a
/// fresh cheap start gets. A start told its model at launch (`label` is
/// `Some`) runs on the engine's own named model and is never blocked; the
/// default profile falls back to Claude Code's own settings instead.
///
/// This performs the single reachability probe itself; callers that already
/// hold a sampled verdict use [`cheap_relay_blocked_message`] directly.
pub(super) fn cheap_relay_blocked(
    relay: Option<&ModelRelay>,
    model: ModelProfile,
    label: Option<&str>,
) -> Option<String> {
    if label.is_some() || model != ModelProfile::Cheap {
        return None;
    }
    let reachable = relay.is_some_and(ModelRelay::reachable);
    (!reachable).then(|| cheap_relay_blocked_message(relay))
}

impl Bridge {
    /// What an engine on `model` launches with: the relay it goes through
    /// and its configuration directory, which its driver makes its settings
    /// of ([`AgentDriver::launch`], Claude Code's inline settings), with
    /// the summary for the record ([`LaunchSummary`]), or why it cannot
    /// start. The default profile falls back on Claude Code's own
    /// settings (the gateway, its own small model) when the relay is down,
    /// and its summary names no relay; the cheap profile has no fallback,
    /// and fails where its sender sees it.
    pub(super) fn engine_settings(
        &self,
        claimed: &Claimed,
        model: ModelProfile,
        report: &mut TickReport,
    ) -> Result<(Option<ModelRelay>, Option<String>, LaunchSummary), String> {
        let relay = self.config.model_relay.as_ref();
        let reachable = relay.filter(|relay| relay.reachable());
        let config_dir = self.claude_config_dir(&claimed.session_id);
        let settings =
            |relay: Option<&ModelRelay>| launch_settings(relay, model, config_dir.clone());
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
            // The cheap profile has no fallback. This arm is reached only
            // with `reachable == None` (the first arm catches every sampled
            // reachable relay), so report the canonical message straight
            // from the single sample: no second probe and no `.expect()`
            // that could panic if the relay recovered between probes.
            (ModelProfile::Cheap, ..) => Err(cheap_relay_blocked_message(relay)),
        }
    }

    /// End a start that failed as lost; the failure names `why` first.
    /// `discard` only when the log shows its prompt was never typed
    /// (nothing ran in it, so an unmount loses nothing). Otherwise the
    /// prompt may have reached the engine: a final checkpoint that fails
    /// keeps the workspace, and the end stays due, as a Stop's does.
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

    /// Whether the log shows this command's typing never began, after
    /// folding what this tick appended: only then may its start be
    /// discarded.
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

    /// The agent's branch, created at `from` (else at the base) unless it
    /// exists. Returns where a new branch began; an existing branch ignores
    /// `from`, with a warning.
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

    /// A new Claude session gets its id from the Bridge, recorded before the
    /// engine starts, so the transcript it will write is known. Returns the
    /// id, or `None` when the engine names its own session or one is resumed.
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

    /// Where `driver`'s engine writes the transcript of `native` when it
    /// runs in `workspace`, from its home ([`BridgeConfig::engine_home`](super::config::BridgeConfig::engine_home)).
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

    /// The driver of the engine `session` last started
    /// ([`driver_or_default`]: Claude Code's for a session that never ran
    /// one, or ran one no driver is registered for).
    pub(super) fn session_driver(&self, session: &SessionId) -> &'static dyn AgentDriver {
        driver_or_default(
            self.sessions
                .get(session)
                .map_or(crate::driver::DEFAULT, |view| view.engine.as_str()),
        )
    }

    /// The Claude Code directory the engine of `session` runs with
    /// (`CLAUDE_CONFIG_DIR` in the environment it gets, issue #79), when it
    /// is not the user's own `~/.claude`.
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
