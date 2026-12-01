//! Starting an execution: the start command and its preparation.

use std::collections::HashSet;

use super::active::{Active, Begin};
use super::config::{ENGINE_UNAVAILABLE, EngineViewPolicy, ModelRelay};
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
        // Another Bridge may have started the session since this tick read
        // the log; the log refuses a second start either way.
        self.catch_up()?;
        if let Some(handled) = self.started_before(claimed, prompt) {
            return handled;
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
        // A resumed session's transcript holds the earlier executions' lines:
        // this execution's are the ones after its length now.
        let transcript_from = match native
            .map(|native| self.resumed_transcript(claimed, (driver, &workspace), native, report))
            .transpose()
        {
            Ok(length) => length.flatten(),
            Err(why) => return finished(self.give_up_mount(claimed, &workspace, why)),
        };
        let (native, transcript_from) = resumable(claimed, driver, native, transcript_from, report);
        self.link_parent_session(claimed, parent, &workspace)?;
        // The host's preparation of the mounted workspace (a contracted
        // task's context) comes before anything is launched in it.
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
        // The event goes first: a crash after it leaves a recorded execution
        // whose missing terminal the next tick ends as lost.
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
            // Whether it reached the log is unknown: the mount goes either
            // way. A recorded execution without its terminal or workspace
            // ends as lost on the next tick.
            Err(error) => {
                self.give_up_mount(claimed, &active.workspace, error.to_string());
                return Err(error);
            }
        }
        self.prepared.remove(&claimed.command_id);
        self.launch_and_prompt(claimed, &active, native, &prepared, prompt, report)
    }

    /// Before a `fresh` start (not a resume) of an engine that names its
    /// own session, list the conversations already below its home: none of
    /// them is the execution's ([`Self::bind_reported`]). Listed before the
    /// launch and handed to the view's execution when its record is folded
    /// ([`Active::preexisting_natives`]).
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

    /// Whether launches of `driver` must be wrapped in [`BridgeConfig::engine_view`](super::config::BridgeConfig::engine_view):
    /// true for `Guard::Sandbox` engines (`agy`) and for Claude Code (on
    /// its own models or Seed Serving's, `ccr`) when
    /// `BridgeConfig::claude_sandbox` is enabled (`SPAWN_CLAUDE_SANDBOX=1`).
    pub(super) fn uses_engine_view(&self, driver: &dyn AgentDriver) -> bool {
        driver.traits().guard == crate::driver::Guard::Sandbox
            || (crate::driver::runs_claude_code(driver.id()) && self.config.claude_sandbox)
    }

    /// Workspace ID rewritten to [`EngineView::canonical_workspace`](crate::port::EngineView::canonical_workspace) when active
    /// for `driver`, matching the working directory the sandboxed engine hashes
    /// for session transcripts (`ClaudeDriver::transcript_path`).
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

    /// Why `driver`'s engine cannot start on this host for want of a
    /// filesystem view: it has no deny rules of its own
    /// ([`crate::driver::Guard::Sandbox`]), the host requires a view for
    /// it ([`BridgeConfig::engine_view`](super::config::BridgeConfig::engine_view)) and has none. Checked before
    /// anything is mounted; the view of the launch itself is made at the
    /// launch ([`Self::launch`]).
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

    /// Why `driver`'s engine cannot run on this terminal host: an engine
    /// that is not Claude Code is followed through the host's own agent
    /// readings (its session, its state), which a host with none (tmux)
    /// cannot give. Claude Code, on its own models or on Seed Serving's
    /// (`ccr`), is followed through its transcript on any host.
    fn no_agent_host(
        &self,
        claimed: &Claimed,
        driver: &dyn AgentDriver,
        workspace: &WorkspaceId,
    ) -> Option<String> {
        if crate::driver::runs_claude_code(driver.id()) {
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

    /// Choose and retain everything a start decided before its mount. On a
    /// later claim the same model, fork, settings and launch summary are used.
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
        // Only the engines this host enables (`SPAWN_ENGINES`) start, and
        // one other than Claude Code only with its model named, by the
        // start (`model_label`) or the host (`SPAWN_<ENGINE>_MODEL`): an
        // engine left to pick its own may pick its costliest.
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
        let ccr = driver.id() == crate::driver::CCR_ID;
        if ccr && let Some(why) = self.ccr_refusal(label.as_deref(), relay.as_ref()) {
            return Ok(Err(why));
        }
        // An engine told its model at launch runs on no relay of Claude
        // Code's: its launch summary is the model it runs, which a resume
        // of the session reads back (`SessionView::model_label`). Claude
        // Code on Seed Serving (`ccr`) keeps its relay and configuration
        // directory, and runs its label in every slot.
        if label.is_some() {
            let base = if ccr {
                launch
            } else {
                LaunchSummary::default()
            };
            launch = LaunchSummary {
                model: label.clone(),
                small_model: if ccr {
                    label.clone()
                } else {
                    base.small_model.clone()
                },
                ..base
            };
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

impl Bridge {
    /// Why a `ccr` start on `label` through `relay` (the reachable one) is
    /// not made: its label is no Seed Serving label (any other would reach
    /// another provider through the relay), there is no relay (Seed
    /// Serving's labels would go to Claude Code's own gateway, which does
    /// not serve them), or the relay serves no CCR route
    /// ([`ModelRelay::ccr_ready`], the capability probe's check too).
    fn ccr_refusal(&self, label: Option<&str>, relay: Option<&ModelRelay>) -> Option<String> {
        if let Some(named) = label.filter(|named| !crate::driver::is_ccr_model_label(named)) {
            return Some(ccr_label_refused(named));
        }
        if let Some(relay) = relay {
            return relay.ccr_ready().err().map(|why| {
                format!(
                    "engine {} runs only through the model relay's CCR route, and the relay at \
                     {} is not ready: {why}",
                    crate::driver::CCR_ID,
                    LaunchSummary::relay_origin(&relay.url)
                        .unwrap_or_else(|| "(address withheld)".to_string())
                )
            });
        }
        let state = self.config.model_relay.as_ref().map_or_else(
            || "not configured".to_string(),
            |configured| {
                format!(
                    "unreachable at {}",
                    LaunchSummary::relay_origin(&configured.url)
                        .unwrap_or_else(|| "(address withheld)".to_string())
                )
            },
        );
        Some(format!(
            "engine {} needs the model relay (SPAWN_MODEL_RELAY), which is {state}",
            crate::driver::CCR_ID
        ))
    }
}

/// Why a `ccr` start on `label` is refused: not a Seed Serving model label.
fn ccr_label_refused(label: &str) -> String {
    format!(
        "engine {} runs only Seed Serving model labels ({}), not {label:?}: another would \
         reach another provider through the model relay",
        crate::driver::CCR_ID,
        crate::driver::CCR_MODEL_PREFIXES
            .iter()
            .map(|prefix| format!("{prefix}…"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// What a resume resumes: `native` and its transcript's length, or nothing
/// when the Bridge named that session for an engine that never wrote its
/// transcript (one stopped at a first-run screen before its first prompt,
/// say). A resume of such a session exits at once, and so would every retry:
/// its engine starts afresh under a native session of its own, as a start's
/// does, and the prompt is typed all the same. An engine that names its own
/// sessions ([`SessionBinding::Reported`]) used the one it reported, which
/// is resumed whatever the Bridge finds on disk.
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
