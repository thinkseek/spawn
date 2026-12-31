//! Starting an execution: the start command and its preparation.

use std::collections::HashSet;

use super::active::{Active, Begin};
use super::config::{ENGINE_UNAVAILABLE, EngineViewPolicy};
use super::follow::{Binding, Follow};
use super::mounts::{MOUNT_POLL_RETRY, MountProgress};
use super::prompt_state::PreparedStart;
use super::report::TickReport;
use super::state::{Bridge, Handled};
use super::steps_state::mount_released_key;
use crate::command::{Claimed, Outcome};
use crate::driver::{AgentDriver, SessionBinding};
use crate::event::{CommandStep, EventKind, LaunchSummary, ModelProfile, Source};
use crate::id::{AgentId, BranchName, ExecutionId, TerminalName, WorkspaceId};
use crate::port::StoreError;

impl Bridge {
    pub(super) fn start(
        &mut self,
        claimed: &Claimed,
        begin: &Begin<'_>,
        report: &mut TickReport,
    ) -> Result<Handled, StoreError> {
        let Begin {
            prompt,
            parent,
            native,
            driver,
            ..
        } = *begin;
        let finished = |outcome| Ok(Handled::Finished(outcome));
        self.catch_up()?;
        if let Some(handled) = self.started_before(claimed, prompt) {
            return handled;
        }
        if let Some(admission) = &self.execution_admission
            && let Some(retry) = admission.check(claimed)?
        {
            return Ok(Handled::Waiting { retry });
        }
        let branch = BranchName::for_agent(&claimed.agent_id);
        let prepared = match self.prepare_start(claimed, &branch, begin, report)? {
            Ok(prepared) => prepared,
            Err(why) => return finished(self.fail_prepared_start(claimed, why)),
        };
        let workspace = match self.mount_for_start(claimed, &branch)? {
            MountProgress::Ready(workspace) => workspace,
            MountProgress::Pending => {
                return Ok(Handled::Waiting {
                    retry: MOUNT_POLL_RETRY,
                });
            }
            MountProgress::Failed(why) => return finished(Outcome::Failed(why)),
        };
        if let Some(why) = self.no_agent_host(claimed, driver, &workspace) {
            return finished(self.give_up_mount(claimed, &workspace, why));
        }
        let transcript_from = match native
            .map(|native| self.resumed_transcript(claimed, (driver, &workspace), native, report))
            .transpose()
        {
            Ok(length) => length.flatten(),
            Err(why) => return finished(self.give_up_mount(claimed, &workspace, why)),
        };
        let (native, transcript_from) = resumable(claimed, driver, native, transcript_from, report);
        self.link_parent_session(claimed, parent, &workspace)?;
        if let Some(hook) = &self.start_hook
            && let Err(why) = hook.before_launch(claimed, std::path::Path::new(workspace.path()))
        {
            return finished(self.give_up_mount(claimed, &workspace, why));
        }
        let active = Active {
            execution_id: ExecutionId::for_command(claimed.command_id),
            workspace,
            driver: prepared.driver,
            checkpoint: None,
            reported_end: None,
            unmounting: false,
            follow: Follow {
                binding: Binding::resumed(native.is_some()),
                ..Follow::default()
            },
            started_at: u64::try_from(self.clock.now().0).unwrap_or(0),
            preexisting_natives: HashSet::new(),
        };
        self.list_preexisting(
            native.is_none(),
            &claimed.agent_id,
            prepared.driver,
            &active,
        );
        let recorded = self.append(
            &claimed.agent_id,
            &claimed.session_id,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:started", active.execution_id)),
            EventKind::ExecutionStarted {
                engine: prepared.driver.id().to_string(),
                workspace: active.workspace.clone(),
                command_id: claimed.command_id,
                fork: prepared.fork.clone(),
                model: prepared.model,
                transcript_from,
                launch: (!prepared.launch.is_empty()).then(|| prepared.launch.clone()),
            },
        );
        match recorded {
            Ok(()) => {}
            Err(StoreError::Rejected(why)) => {
                return self
                    .refused_start(claimed, &active.workspace, why)
                    .map(Handled::Finished);
            }
            Err(error) => {
                self.give_up_mount(claimed, &active.workspace, error.to_string());
                return Err(error);
            }
        }
        self.prepared.remove(&claimed.command_id);
        self.launch_and_prompt(claimed, &active, native, &prepared, prompt, report)
    }

    fn list_preexisting(
        &mut self,
        fresh: bool,
        agent_id: &AgentId,
        driver: &dyn AgentDriver,
        active: &Active,
    ) {
        if !fresh || driver.traits().session != SessionBinding::Reported {
            return;
        }
        if let Some(dir) =
            driver.session_scan_dir_for(&self.config.home_of(driver), Some(agent_id.as_str()))
            && let Ok(names) = self.terminals.list_dirs_up_to(
                &active.workspace,
                &dir,
                self.config.session_scan_limit.max(1),
            )
        {
            self.preexisting.insert(
                active.execution_id.clone(),
                names
                    .into_iter()
                    .take(self.config.session_scan_limit.max(1))
                    .collect(),
            );
        }
    }

    pub(super) fn uses_engine_view(&self, driver: &dyn AgentDriver) -> bool {
        driver.traits().guard == crate::driver::Guard::Sandbox
            || (driver.id() == crate::driver::DEFAULT
                && self.config.claude_view == super::config::ClaudeView::Sandboxed)
    }

    pub(super) fn effective_transcript_workspace(
        &self,
        driver: &dyn AgentDriver,
        workspace: &WorkspaceId,
    ) -> WorkspaceId {
        if self.uses_engine_view(driver)
            && let EngineViewPolicy::Required(Ok(view)) = &self.config.engine_view
            && let Some(cw) = view.canonical_workspace()
        {
            return WorkspaceId::new(format!("{}:{}", workspace.sandbox(), cw.display()))
                .unwrap_or_else(|_| workspace.clone());
        }
        workspace.clone()
    }

    fn no_engine_view(&self, driver: &dyn AgentDriver) -> Option<String> {
        if !self.uses_engine_view(driver) {
            return None;
        }
        match &self.config.engine_view {
            EngineViewPolicy::Required(Err(why)) => Some(format!(
                "{ENGINE_UNAVAILABLE}: engine {} runs only inside \
                 a filesystem view (SPAWN_ENGINE_VIEW=required), which this host has none of: {why}",
                driver.id()
            )),
            EngineViewPolicy::Required(Ok(_)) | EngineViewPolicy::Off => None,
        }
    }

    fn no_agent_host(
        &self,
        claimed: &Claimed,
        driver: &dyn AgentDriver,
        workspace: &WorkspaceId,
    ) -> Option<String> {
        if driver.id() == crate::driver::DEFAULT {
            return None;
        }
        let terminal = TerminalName::for_execution(&ExecutionId::for_command(claimed.command_id));
        (!matches!(self.terminals.agent(&terminal, workspace), Ok(Some(_)))).then(|| {
            format!(
                "engine {} needs the herdr terminal backend (SPAWN_TERMINAL_BACKEND=herdr): this \
                 terminal host reads no agent",
                driver.id()
            )
        })
    }

    fn fail_prepared_start(&self, claimed: &Claimed, why: String) -> Outcome {
        let steps = self.recorded_steps(claimed);
        if let Some(workspace) = steps.mounted
            && !steps.released
        {
            if self.workspaces.is_mounted(&workspace) {
                return self.give_up_mount(claimed, &workspace, why);
            }
            let _ = self.append(
                &claimed.agent_id,
                &claimed.session_id,
                None,
                Source::Bridge,
                Some(mount_released_key(claimed.command_id, steps.mounts.max(1))),
                EventKind::CommandStepped {
                    command_id: claimed.command_id,
                    step: CommandStep::MountReleased,
                    workspace: Some(workspace),
                },
            );
        }
        Outcome::Failed(why)
    }

    fn prepare_start(
        &mut self,
        claimed: &Claimed,
        branch: &BranchName,
        begin: &Begin<'_>,
        report: &mut TickReport,
    ) -> Result<Result<PreparedStart, String>, StoreError> {
        if let Some(prepared) = self.prepared.get(&claimed.command_id) {
            return Ok(Ok(prepared.clone()));
        }
        let Begin {
            from,
            model,
            model_label,
            driver,
            ..
        } = *begin;
        let mut label = None;
        if driver.id() != crate::driver::DEFAULT {
            match self.config.engine_home(driver.id()) {
                None => {
                    return Ok(Err(format!(
                        "engine {} is not enabled on this host: SPAWN_ENGINES does not name it",
                        driver.id()
                    )));
                }
                Some(home) => match model_label.map(str::to_string).or(home.model.clone()) {
                    Some(named) => label = Some(named),
                    None => {
                        return Ok(Err(format!(
                            "engine {} has no model named: the start names no model_label and \
                             this host none (SPAWN_{}_MODEL)",
                            driver.id(),
                            driver.id().to_ascii_uppercase()
                        )));
                    }
                },
            }
        } else if let Some(named) = model_label.map(str::trim).filter(|l| !l.is_empty()) {
            label = Some(named.to_string());
        }
        if let Some(why) = self.no_engine_view(driver) {
            return Ok(Err(why));
        }
        let model = model.unwrap_or_else(|| {
            self.sessions
                .get(&claimed.session_id)
                .map_or(ModelProfile::Default, |view| view.model)
        });
        let (relay, config_dir, mut launch) = match self.engine_settings(claimed, model, report) {
            Ok(settings) => settings,
            Err(why) => return Ok(Err(why)),
        };
        if let Some(named) = &label {
            if driver.id() == crate::driver::DEFAULT {
                launch.model = Some(named.clone());
            } else {
                launch = LaunchSummary {
                    model: Some(named.clone()),
                    ..LaunchSummary::default()
                };
            }
        }
        let fork = match self.ensure_branch(claimed, branch, from, report) {
            Ok(fork) => fork,
            Err(why) => return Ok(Err(why)),
        };
        self.merge_main_at_start(claimed, branch, report)?;
        let prepared = PreparedStart {
            driver,
            relay,
            config_dir,
            launch,
            model,
            model_label: label,
            fork,
        };
        self.prepared.insert(claimed.command_id, prepared.clone());
        Ok(Ok(prepared))
    }
}

fn resumable<'a>(
    claimed: &Claimed,
    driver: &dyn AgentDriver,
    native: Option<&'a str>,
    transcript_from: Option<u64>,
    report: &mut TickReport,
) -> (Option<&'a str>, Option<u64>) {
    match native {
        Some(id)
            if driver.session_binding().binding() == SessionBinding::Assigned
                && transcript_from.unwrap_or(0) == 0 =>
        {
            report.warnings.push(format!(
                "{}: native session {id} wrote no transcript, so there is nothing to resume; \
                 its engine starts afresh",
                claimed.session_id
            ));
            (None, None)
        }
        native => (native, transcript_from),
    }
}
