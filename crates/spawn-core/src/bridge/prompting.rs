//! Launching an engine and handing it its first prompt.

use std::sync::Arc;

use super::active::Active;
use super::prompt_state::PreparedStart;
use super::report::TickReport;
use super::state::{Bridge, Handled};
use crate::command::{Claimed, Outcome};
use crate::driver::{AgentDriver, EngineLaunch, NativeSession};
use crate::event::{EventKind, Source};
use crate::id::WorkspaceId;
use crate::port::{Runner, ServerSeen, StoreError};
use crate::transcripts;

impl Bridge {
    /// The engine of a recorded execution started in its terminal, then its
    /// prompt typed (an engine that never got its prompt is abandoned).
    pub(super) fn launch_and_prompt(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        native: Option<&str>,
        prepared: &PreparedStart,
        prompt: &str,
        report: &mut TickReport,
    ) -> Result<Handled, StoreError> {
        let fresh = self.name_session(claimed, native, active)?;
        let session = match (native, fresh.as_deref()) {
            (Some(id), _) => NativeSession::Resume(id),
            (None, Some(id)) => NativeSession::New(id),
            (None, None) => NativeSession::Unnamed,
        };
        let launched = self.launch(
            claimed,
            active,
            &EngineLaunch {
                session,
                relay: prepared.relay.as_ref(),
                profile: prepared.model,
                config_dir: prepared.config_dir.as_deref(),
                cwd: Some(active.workspace.path()),
                model: prepared.model_label.as_deref(),
            },
        );
        let launch = match launched {
            Ok(launch) => launch,
            Err(why) => {
                return self
                    .abandon(claimed, active, why, true)
                    .map(Handled::Finished);
            }
        };
        if let Err(error) = self.terminals.start(&launch) {
            return self
                .abandon(claimed, active, format!("start terminal: {error}"), true)
                .map(Handled::Finished);
        }
        if let Some(runners) = self.runners.as_mut() {
            runners.insert(active.terminal(), Runner::Running);
        }
        self.record_terminal_server(claimed, active, report)?;
        if prompt.is_empty() {
            return Ok(Handled::Finished(Outcome::Succeeded));
        }
        self.prompt_engine(claimed, active, prompt)
    }

    /// Record the terminal server the execution's terminal just started on
    /// (`execution.terminal_started`): the server that runs it, told by its
    /// identity, which the recovery compares with the one that answers when
    /// the execution ends. Read after the start, which may be what started
    /// the server. A host that cannot tell its server records nothing; a
    /// server gone already, or a record that failed for a reason the store
    /// answered, is warned once, naming the execution: the recovery then
    /// reads the server's start against the execution's record. A database
    /// that cannot be reached is not a warn-and-continue: the error propagates
    /// so the pass ends and the loop reconnects and retries the record
    /// ([`crate::port::is_unreachable`], #360).
    pub(super) fn record_terminal_server(
        &self,
        claimed: &Claimed,
        active: &Active,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let server = match self.terminals.server() {
            ServerSeen::Answers(Some(server)) => server,
            ServerSeen::Answers(None) => return Ok(()),
            ServerSeen::Gone => {
                report.warnings.push(format!(
                    "{}: {}: record its terminal server: no terminal server answers after its start",
                    claimed.session_id, active.execution_id
                ));
                return Ok(());
            }
        };
        if let Err(error) = self.append(
            &claimed.agent_id,
            &claimed.session_id,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:terminal_started", active.execution_id)),
            EventKind::TerminalStarted { server },
        ) {
            if crate::port::is_unreachable(&error.to_string()) {
                return Err(error);
            }
            report.warnings.push(format!(
                "{}: {}: record its terminal server (pid {}, started at {} ms): {error}",
                claimed.session_id, active.execution_id, server.pid, server.started_at_ms
            ));
        }
        Ok(())
    }

    /// Advance a started engine's prompt by at most one capture, answering
    /// its trust dialog first when it shows ([`Self::prompt_step`]). An
    /// engine that never got its prompt must not look alive: it is abandoned.
    pub(super) fn prompt_engine(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        prompt: &str,
    ) -> Result<Handled, StoreError> {
        match self.prompt_step(claimed, active, prompt)? {
            Handled::Finished(Outcome::Failed(why)) => {
                let discard = self.never_typed(claimed, active)?;
                self.abandon(claimed, active, why, discard)
                    .map(Handled::Finished)
            }
            Handled::Finished(outcome) => {
                self.catch_up()?;
                Ok(Handled::Finished(outcome))
            }
            waiting @ Handled::Waiting { .. } => Ok(waiting),
        }
    }

    /// Before a resume of `native`: its transcript is where the engine
    /// reads it, put back from the archive when it went missing or lost its
    /// head, or why the resume cannot go on ([`transcripts::restore`]).
    pub(super) fn ready_transcript(
        &self,
        claimed: &Claimed,
        (driver, workspace): (&dyn AgentDriver, &WorkspaceId),
        native: &str,
        report: &mut TickReport,
    ) -> Result<(), String> {
        let path = self.transcript_of(driver, workspace, Some(claimed.agent_id.as_str()), native);
        let read_before = self
            .sessions
            .get(&claimed.session_id)
            .is_some_and(|view| view.transcript_read);
        let had = self
            .archive_mask
            .as_deref()
            .map(crate::port::ArchiveMask::mask);
        let current = |mask: &Arc<crate::mask::Mask>| {
            self.archive_mask
                .as_deref()
                .is_some_and(|source| source.current(mask))
        };
        let (mask, why) = match &had {
            None => (None, None),
            Some(Ok(mask)) => (Some(mask.clone()), None),
            Some(Err(why)) => (None, Some(format!("the credential mask: {why}"))),
        };
        let still = || mask.as_ref().is_some_and(&current);
        let keeper = self
            .transcripts
            .as_deref()
            .map(|archive| transcripts::Keeper {
                archive,
                mask: match (&mask, &why) {
                    (_, Some(why)) => Err(why.as_str()),
                    (Some(mask), None) => Ok(Some(transcripts::Masking {
                        mask: mask.clone(),
                        current: &still,
                    })),
                    (None, None) => Ok(None),
                },
            });
        let restored = transcripts::restore(
            self.terminals.as_ref(),
            keeper,
            workspace,
            &path,
            &claimed.agent_id,
            native,
            read_before,
        )?;
        match restored {
            Some(transcripts::Restored::Written { bytes }) => report.warnings.push(format!(
                "{}: {path} was missing; restored {bytes} bytes from the transcript archive",
                claimed.session_id
            )),
            Some(transcripts::Restored::Replaced { bytes, had }) => report.warnings.push(format!(
                "{}: {path} held {had} bytes and the transcript archive more (it lost its head); \
                 restored {bytes} bytes, every byte it held among them",
                claimed.session_id
            )),
            Some(transcripts::Restored::Left { had }) => report.warnings.push(format!(
                "{}: {path} ({had} bytes) was not restored from the transcript archive: it is \
                 not the archive's latest copy of it, or a copy of it is masked (a present file \
                 is never replaced by masked bytes), or the credential mask could not be had to \
                 archive it first{}; it is resumed as it is, and the archive keeps every copy it \
                 made",
                claimed.session_id,
                why.as_deref()
                    .map(|why| format!(" ({why})"))
                    .unwrap_or_default()
            )),
            None => {}
        }
        Ok(())
    }
}
