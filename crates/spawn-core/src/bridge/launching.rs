//! Launching an engine (in its filesystem view or not) and typing its
//! prompt.

use super::active::Active;
use super::config::{ENGINE_UNAVAILABLE, EngineViewPolicy};
use super::files::exit_file;
use super::input_rules::{MAY_HAVE_TYPED, TRUST_OFF, Untyped};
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
                // Claude Code on Seed Serving (`ccr`) is Claude Code's
                // program in Claude Code's home: its view is Claude Code's.
                let engine = if crate::driver::runs_claude_code(active.driver.id()) {
                    crate::driver::DEFAULT
                } else {
                    active.driver.id()
                };
                let words = view
                    .wrap(&ViewedLaunch {
                        engine,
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

    /// The terminal launch of `active`'s engine: the runner (`spawn run`)
    /// of the engine's program, with the environment of the host, the
    /// session and the engine. An engine with no deny rules of its own
    /// ([`crate::driver::Guard::Sandbox`]) runs inside the host's
    /// filesystem view ([`BridgeConfig::engine_view`](super::config::BridgeConfig::engine_view)): the launch's
    /// program is the view's (`bwrap`), and the runner is what it runs.
    /// Why the view cannot be made is the error, and nothing starts.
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
        // What the engine needs of its own (none for Claude Code).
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
        // The runner writes the exit status where the Bridge reads it: the
        // pane needs no login of its own.
        let exit_file_path = exit_file(active);
        environment.push(("SPAWN_EXIT_FILE".to_string(), exit_file_path.clone()));
        // Where the agent's answers to its messages go (`spawn ack`): its
        // workspace, which the loop reads, whatever directory its shell is
        // in. No login either.
        environment.push((
            "SPAWN_WORKSPACE".to_string(),
            active.workspace.path().to_string(),
        ));
        let view_engine_home =
            if crate::driver::runs_claude_code(active.driver.id()) && self.config.claude_sandbox {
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

    /// Advance the wait for the engine's input box by one capture, then type
    /// `prompt` if it is ready. Progress is retained between claims; no
    /// `waiting` step is written, so this Start or Resume still blocks later
    /// commands on its session.
    ///
    /// The Bridge exported the workspace itself, for a fresh session and a
    /// resume alike, so it answers the engine's trust dialog in both: trust
    /// lives in the engine's own config (`~/.claude.json`), which can forget
    /// a workspace its session ran in while the transcript survives.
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
            // The trust dialog comes before the engine starts up, so answering
            // it restarts the budget instead of spending it. A failed capture,
            // or staging refused before any key went, spends one attempt: only
            // a terminal that is gone ends the wait early.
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
            // The engine says it will not run what it was started on (agy's
            // unknown model): the start fails now, never waits on it.
            if let Some(why) = active.driver.start_refusal(&pane) {
                return Ok(Handled::Finished(Outcome::Failed(why)));
            }
            let reading = active.driver.read_screen(&pane);
            progress.prompt_seen |= reading.state != ScreenState::Unknown;
            // The Bridge exported this directory itself, so it trusts it,
            // whether the session is fresh or resumed. Answer once (a second
            // answer would land in the input box), and only the dialog itself:
            // on two equal reads, before any prompt.
            if !self.config.auto_trust
                && !progress.prompt_seen
                && active.driver.startup_answer(&pane).is_some()
            {
                // SPAWN_AUTO_APPROVE=off: nothing answers it but a person.
                progress.transient = Some(TRUST_OFF.to_string());
                return Ok(self.prompt_retry(&progress));
            }
            if !progress.answered_trust
                && !progress.prompt_seen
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
                // A lost lease can reclaim the command. Keep the screen
                // progress, especially the trust answer already sent.
                self.prompting.insert(claimed.command_id, progress);
                Err(error)
            }
            finished => finished,
        }
    }
}
