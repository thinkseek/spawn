//! Launching an engine (in its filesystem view or not) and typing its

use super::active::Active;
use super::config::{ENGINE_UNAVAILABLE, EngineViewPolicy};
use super::files::exit_file;
use super::input_rules::{MAY_HAVE_TYPED, TRUST_OFF, Untyped};
use super::prompt_state::PromptStage;
use super::state::{Bridge, Handled};
use crate::command::{Claimed, Outcome};
use crate::driver::EngineLaunch;
use crate::event::{EventKind, Source};
use crate::port::{Launch, StoreError, ViewedLaunch};
use crate::screen::ScreenState;

impl Bridge {
    fn wrap_launch_view(
        &self,
        claimed: &Claimed,
        active: &Active,
        engine_home: &str,
        exit_file_path: &str,
        program: &mut String,
        arguments: &mut Vec<String>,
    ) -> Result<(), String> {
        if !self.uses_engine_view(active.driver) {
            return Ok(());
        }
        match &self.config.engine_view {
            EngineViewPolicy::Off => Ok(()),
            EngineViewPolicy::Required(Err(why)) => Err(format!(
                "{ENGINE_UNAVAILABLE}: engine {} runs only inside a filesystem view, \
                 which this host has none of: {why}",
                active.driver.id()
            )),
            EngineViewPolicy::Required(Ok(view)) => {
                let words = view
                    .wrap(&ViewedLaunch {
                        engine: active.driver.id(),
                        workspace: active.workspace.path(),
                        engine_home,
                        worker_id: Some(claimed.agent_id.as_str()),
                        exit_file: Some(exit_file_path),
                    })
                    .map_err(|why| {
                        format!(
                            "{ENGINE_UNAVAILABLE}: engine {}: its filesystem view ({}) \
                             cannot be made: {why}",
                            active.driver.id(),
                            view.name()
                        )
                    })?;
                let Some((view_program, view_arguments)) = words.split_first() else {
                    return Err(format!(
                        "{ENGINE_UNAVAILABLE}: engine {}: its filesystem view ({}) gave \
                         no program",
                        active.driver.id(),
                        view.name()
                    ));
                };
                let mut wrapped = view_arguments.to_vec();
                wrapped.push(std::mem::take(program));
                wrapped.append(arguments);
                *arguments = wrapped;
                program.clone_from(view_program);
                Ok(())
            }
        }
    }

    pub(super) fn launch(
        &self,
        claimed: &Claimed,
        active: &Active,
        run: &EngineLaunch<'_>,
    ) -> Result<Launch, String> {
        let home = self.config.home_of(active.driver);
        let canonical_cwd = self
            .uses_engine_view(active.driver)
            .then(|| match &self.config.engine_view {
                EngineViewPolicy::Required(Ok(view)) => {
                    view.canonical_workspace().map(|p| p.display().to_string())
                }
                _ => None,
            })
            .flatten();
        let driver_run = crate::driver::EngineLaunch {
            cwd: canonical_cwd.as_deref().or(run.cwd),
            ..*run
        };
        let plan = active.driver.launch(&home, &driver_run);
        let mut arguments = vec!["run".to_string(), "--".to_string(), plan.program];
        arguments.extend(plan.arguments);
        let mut environment = self.config.environment.clone();
        if let Some(launch) = &self.config.launch_environment {
            for (name, value) in launch.environment() {
                environment.retain(|(known, _)| *known != name);
                environment.push((name, value));
            }
        }
        for (session, overrides) in &self.config.session_environment {
            if session != claimed.session_id.as_str() {
                continue;
            }
            for (name, value) in overrides {
                environment.retain(|(known, _)| known != name);
                environment.push((name.clone(), value.clone()));
            }
        }
        for (name, value) in plan.environment {
            environment.retain(|(known, _)| *known != name);
            environment.push((name, value));
        }
        environment.push(("SPAWN_AGENT_ID".to_string(), claimed.agent_id.to_string()));
        environment.push((
            "SPAWN_SESSION_ID".to_string(),
            claimed.session_id.to_string(),
        ));
        environment.push((
            "SPAWN_EXECUTION_ID".to_string(),
            active.execution_id.to_string(),
        ));
        let exit_file_path = exit_file(active);
        environment.push(("SPAWN_EXIT_FILE".to_string(), exit_file_path.clone()));
        environment.push((
            "SPAWN_WORKSPACE".to_string(),
            active.workspace.path().to_string(),
        ));
        let view_engine_home = if active.driver.id() == crate::driver::DEFAULT
            && self.config.claude_view == super::config::ClaudeView::Sandboxed
        {
            self.claude_config_dir(&claimed.session_id)
                .unwrap_or_else(|| {
                    let sessions = std::path::Path::new(&home.sessions);
                    if sessions.file_name().and_then(|s| s.to_str()) == Some("projects") {
                        sessions
                            .parent()
                            .map_or_else(|| home.sessions.clone(), |p| p.display().to_string())
                    } else {
                        home.sessions.clone()
                    }
                })
        } else {
            home.sessions.clone()
        };
        let mut program = self.config.spawn_program.clone();
        self.wrap_launch_view(
            claimed,
            active,
            &view_engine_home,
            &exit_file_path,
            &mut program,
            &mut arguments,
        )?;
        Ok(Launch {
            terminal: active.terminal(),
            workspace: active.workspace.clone(),
            cwd: active.workspace.path().to_string(),
            program,
            arguments,
            environment,
        })
    }

    pub(super) fn type_prompt(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        prompt: &str,
    ) -> Result<Handled, StoreError> {
        let mut progress = self
            .prompting
            .remove(&claimed.command_id)
            .unwrap_or_default();
        let result = (|| {
            if progress.attempts >= self.config.ready_attempts {
                return Ok(self.prompt_retry(&progress));
            }
            progress.attempts += 1;
            let (pane, guard) = match self.capture_screen(active) {
                Ok(captured) => {
                    progress.last_pane = Some(active.driver.excerpt_source(&captured.pane));
                    let guard = captured.expected_guard();
                    (captured.pane, guard)
                }
                Err(error) => {
                    if self.terminal_gone(active) {
                        return Ok(Handled::Finished(Outcome::Failed(format!(
                            "terminal disappeared: {error}"
                        ))));
                    }
                    progress.transient = Some(format!("capture: {error}"));
                    return Ok(self.prompt_retry(&progress));
                }
            };
            if let Some(why) = active.driver.start_refusal(&pane) {
                return Ok(Handled::Finished(Outcome::Failed(why)));
            }
            let reading = active.driver.read_screen(&pane);
            if reading.state != ScreenState::Unknown {
                progress.stage = PromptStage::PromptSeen;
            }
            if self.config.trust_dialog == super::config::TrustDialog::Owner
                && progress.stage != PromptStage::PromptSeen
                && active.driver.startup_answer(&pane).is_some()
            {
                progress.transient = Some(TRUST_OFF.to_string());
                return Ok(self.prompt_retry(&progress));
            }
            if progress.stage == PromptStage::AwaitingStartup
                && let Some(keys) = active.driver.startup_answer(&pane)
            {
                return self.try_trust_prompt(claimed, active, &pane, guard, keys, &mut progress);
            }
            progress.dialog = None;
            progress.dialog_guard = None;
            progress.last_state = reading.state;
            if !reading.state.accepts_input() {
                return Ok(self.prompt_retry(&progress));
            }
            self.append(
                &claimed.agent_id,
                &claimed.session_id,
                Some(&active.execution_id),
                Source::Bridge,
                Some(format!("{}:screen:ready", active.execution_id)),
                EventKind::ScreenObserved {
                    state: reading.state,
                    evidence: reading.evidence,
                },
            )?;
            match self.type_once(claimed, active, prompt)? {
                Ok(()) => Ok(Handled::Finished(Outcome::Succeeded)),
                Err(Untyped::Refused(error)) => {
                    progress.transient =
                        Some(format!("submit prompt refused before typing: {error}"));
                    Ok(self.prompt_retry(&progress))
                }
                Err(Untyped::Unknown(error)) => Ok(Handled::Finished(Outcome::Failed(format!(
                    "submit prompt: {error}; the prompt {MAY_HAVE_TYPED}"
                )))),
            }
        })();
        match result {
            Ok(waiting @ Handled::Waiting { .. }) => {
                self.prompting.insert(claimed.command_id, progress);
                Ok(waiting)
            }
            Err(error) => {
                self.prompting.insert(claimed.command_id, progress);
                Err(error)
            }
            finished => finished,
        }
    }
}
