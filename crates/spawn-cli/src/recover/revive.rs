//! The way back from the execution's latest interruption: a wait's clear,
//! a resume, an input, a handoff, and the retry of a failed revival.

use serde_json::{Map, Value, json};
use spawn_core::command::CommandAction;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};

use super::credentials::{Credentials, credentials_path};
use super::facts::End;
use super::names::CauseExt;
use super::one::One;
use super::plan::{RevivalEnv, RevivalPlan, plan_auth_retry, plan_handoff, plan_retry_action};
use super::prompts::resume_text_for;
use super::records::{Interrupted, RecoverySchedule, SentOutcome};
use super::schedule::{disk_cleared, model_resumes};
use super::{Cause, Path, RECOVERER};
use crate::supervise;

impl One<'_> {
    /// Take the way back from the execution's latest interruption, if it is
    /// due.
    pub(super) fn resume_path(&mut self) -> Result<(), String> {
        let Some(last) = self.interruptions().last().copied().cloned() else {
            return Ok(());
        };
        match last.effective_path() {
            Path::Final => Ok(()),
            Path::Wait => self.wait_path(&last),
            Path::Resume | Path::Handoff => self.revive(&last, false),
        }
    }

    /// A wait: nothing while the cause holds. When it clears, one
    /// `execution.cleared` record and then the revival.
    fn wait_path(&mut self, last: &Interrupted) -> Result<(), String> {
        if self.cleared_after(last) {
            // Cleared: the revival is due now.
            return self.revive(last, true);
        }
        // The cause still holds: no append may announce its clearing, so the
        // loop re-reads it every probe until it does.
        self.state.open_waits = true;
        match last.cause {
            Cause::ModelUnavailable => {
                // The retry is the revival; the clear is the model's answer
                // to it.
                if self.row.progress.event_id > last.fact_event_id {
                    let mut evidence = Map::new();
                    evidence.insert(
                        "answer_event_id".to_string(),
                        json!(self.row.progress.event_id),
                    );
                    evidence.insert("answer_at_ms".to_string(), json!(self.row.progress.at_ms));
                    self.clear(last, evidence)?;
                    return self.revive(last, true);
                }
                // An engine that ended on it is resumed a bounded number
                // of times in a row; past that, its end is final and the
                // supervisor is told (the dispatcher's digest).
                if let Some(end) = self.execution.end()
                    && !self.revived(last)
                {
                    let resumes = model_resumes(&self.row.executions, &self.execution.id);
                    if resumes >= self.config.model_retries {
                        return self.retries_spent(last, end, resumes);
                    }
                }
                self.revive(last, false)
            }
            Cause::ModelAuth => {
                if let Some(changed) = self.credentials_changed(last) {
                    self.clear(last, changed)?;
                    return self.revive(last, true);
                }
                // One retry every `auth_retry` while the file holds: a
                // long outage of a login must not leave the agent down for
                // good.
                self.auth_retry(last)
            }
            Cause::DiskFull => {
                if let Some(evidence) = self.disk_clear(last) {
                    self.clear(last, evidence)?;
                    return self.revive(last, true);
                }
                Ok(())
            }
            // The pass that reads this reached the database: the clear was
            // recorded with the interruption.
            Cause::DatabaseUnavailable => self.revive(last, true),
            _ => Ok(()),
        }
    }

    /// Whether the terminal host says the execution's runner is no longer
    /// there (its pane dead or gone); a host that cannot tell says nothing.
    fn runner_gone(&self) -> bool {
        let (Ok(id), Ok(workspace)) = (
            spawn_core::id::ExecutionId::new(self.execution.id.as_str()),
            spawn_core::id::WorkspaceId::new(self.execution.workspace.as_deref().unwrap_or("0:/")),
        ) else {
            return false;
        };
        let terminal = spawn_core::id::TerminalName::for_execution(&id);
        matches!(
            self.terminals.runner(&terminal, &workspace),
            Ok(spawn_core::port::Runner::Gone | spawn_core::port::Runner::Untracked(_))
        )
    }

    /// Whether the revival of `last` was already submitted (its key, or a
    /// retry of it).
    fn revived(&self, last: &Interrupted) -> bool {
        let key = self.key_prefix(last);
        self.row
            .commands
            .iter()
            .any(|sent| sent.key == key || sent.key.starts_with(&format!("{key}-")))
    }

    /// The end of an execution whose transient model error was retried
    /// `resumes` times in a row already: recorded once, `model_unavailable`
    /// on the final path, with the failed turn and the setting, and never
    /// revived (a person or the supervisor may resume it).
    fn retries_spent(&mut self, last: &Interrupted, end: &End, resumes: u32) -> Result<(), String> {
        let mut evidence = Map::new();
        for field in ["event_id", "status", "error", "text"] {
            evidence.insert(field.to_string(), last.evidence[field].clone());
        }
        evidence.insert("retries".to_string(), json!(self.config.model_retries));
        evidence.insert("resumes".to_string(), json!(resumes));
        if let Some(code) = end.exit_code {
            evidence.insert("exit_code".to_string(), json!(code));
        }
        if let Some(signal) = end.signal {
            evidence.insert("signal".to_string(), json!(signal));
        }
        let fact = end.event_id.max(last.fact_event_id);
        self.record(
            Cause::ModelUnavailable,
            evidence,
            fact,
            RecoverySchedule::Final,
            "its engine ended on a transient model error again and its retries are spent",
        )?;
        Ok(())
    }

    /// Whether the credentials file changed since the interruption read it;
    /// the evidence when it did.
    fn credentials_changed(&mut self, last: &Interrupted) -> Option<Map<String, Value>> {
        let recorded = &last.evidence["credentials"];
        let path = recorded["path"]
            .as_str()
            .map(str::to_string)
            .or_else(credentials_path)?;
        let key = self.probe_key(last);
        if !self.probe_due(&key) {
            return None;
        }
        let now = Credentials::read(&path)?;
        let was = (recorded["mtime_ms"].as_i64(), recorded["size"].as_u64());
        if was == (Some(now.mtime_ms), Some(now.size)) {
            return None;
        }
        let mut evidence = Map::new();
        evidence.insert("credentials".to_string(), now.json());
        evidence.insert("was".to_string(), json!({"mtime_ms": was.0, "size": was.1}));
        Some(evidence)
    }

    /// The disk has room again; the evidence when it does.
    fn disk_clear(&mut self, last: &Interrupted) -> Option<Map<String, Value>> {
        let key = self.probe_key(last);
        if !self.probe_due(&key) {
            return None;
        }
        let sample = self.disk_sample()?;
        if !disk_cleared(sample.reading.free, sample.floor) {
            return None;
        }
        let mut evidence = Map::new();
        evidence.insert(
            "path".to_string(),
            json!(sample.reading.place.path.display().to_string()),
        );
        evidence.insert("free_bytes".to_string(), json!(sample.reading.free));
        evidence.insert("floor_bytes".to_string(), json!(sample.floor));
        evidence.insert("read_at_ms".to_string(), json!(self.now_ms));
        Some(evidence)
    }

    /// Whether the probe of `key` is due (every `probe`), and mark it.
    fn probe_due(&mut self, key: &str) -> bool {
        match self.state.probes.get(key) {
            Some(at) if self.now_ms.saturating_sub(*at) < self.config.probe => false,
            _ => {
                self.state.probes.insert(key.to_string(), self.now_ms);
                true
            }
        }
    }

    fn probe_key(&self, last: &Interrupted) -> String {
        format!(
            "{}:{}:{}",
            self.row.session_id, self.execution.id, last.attempt
        )
    }

    /// One retry of an expired login, every `auth_retry` while the
    /// credentials file does not change.
    fn auth_retry(&mut self, last: &Interrupted) -> Result<(), String> {
        let env = RevivalEnv {
            execution_id: &self.execution.id,
            engine: self.execution.engine.as_deref(),
            model_label: self.execution.model_label.as_deref(),
            commands: &self.row.commands,
            config: self.config,
            now_ms: self.now_ms,
            live: self.live(),
        };
        let plan = plan_auth_retry(
            &env,
            last,
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
            || {
                resume_prompt(&self.row.session_id, &self.execution.id, last, || {
                    supervise::cluster_capacity(self.store)
                })
            },
            || self.handoff_prompt(last),
        );
        self.apply_plan(plan)
    }

    /// Take the interruption's way back: `input` into the live engine,
    /// `resume` if the execution ended, a `start` for a handoff (its `stop`
    /// first while the execution runs).
    fn revive(&mut self, last: &Interrupted, cleared: bool) -> Result<(), String> {
        let cause = last.cause;
        if cause.path() == Path::Handoff || last.explicit_path() == Some(Path::Handoff) {
            return self.handoff(last);
        }
        let key = self.key_prefix(last);
        // A wait revives once (after its clear); a resume's command is its
        // revival whether or not the wait was cleared.
        if let Some(sent) = self.row.commands.iter().find(|sent| sent.key == key) {
            return match sent.outcome {
                // In flight, cancelled, or done.
                SentOutcome::Pending
                | SentOutcome::Cancelled { .. }
                | SentOutcome::Succeeded { .. } => Ok(()),
                SentOutcome::Failed { .. } => self.retry(last, &key),
            };
        }
        // A wait that cleared is due now: its record's due_ms is when its
        // retry or its clear was expected (an expired login's is half an
        // hour out), and the observation is what made it due.
        let due = if cleared {
            self.now_ms
        } else {
            last.due_ms().unwrap_or(self.now_ms)
        };
        if self.now_ms < due {
            self.state.hold_until(due);
            return Ok(());
        }
        if cause.path() == Path::Wait && !cleared {
            // Not cleared yet: a model wait's retry is its revival (a
            // resume when its engine ended, an input while it stands at
            // its prompt); every other wait waits for its clear.
            if cause != Cause::ModelUnavailable {
                return Ok(());
            }
        }
        if self.live() {
            // An execution that ran through the database outage needs no
            // revival of its own: the loop caught up with it.
            if cause == Cause::DatabaseUnavailable {
                return Ok(());
            }
            // An engine that ended on the model's error is no longer at its
            // prompt, though the Bridge has not recorded its end yet: typing
            // into it would fail, and its end is the resume's (bounded) to
            // answer. The end's record moves the log, and the step runs
            // again.
            if cause == Cause::ModelUnavailable && self.runner_gone() {
                return Ok(());
            }
            self.submit(
                &key,
                CommandAction::Input {
                    text: Self::input_text(last),
                    tags: Vec::new(),
                },
                "nudging the engine at its prompt",
            )
        } else {
            self.submit(
                &key,
                CommandAction::Resume {
                    prompt: Some(resume_prompt(
                        &self.row.session_id,
                        &self.execution.id,
                        last,
                        || supervise::cluster_capacity(self.store),
                    )),
                    model: None,
                },
                "resuming its native session",
            )
        }
    }

    /// A revival whose command failed: again after the resume's backoff,
    /// under a key of its own.
    fn retry(&mut self, last: &Interrupted, key: &str) -> Result<(), String> {
        let execution_id = &self.execution.id;
        let session = self.row.session_id.as_str();
        let store = self.store;
        let live = self.live();
        let plan = plan_retry_action(&self.row.commands, self.config, self.now_ms, key, || {
            if live {
                CommandAction::Input {
                    text: Self::input_text(last),
                    tags: Vec::new(),
                }
            } else {
                CommandAction::Resume {
                    prompt: Some(resume_prompt(session, execution_id, last, || {
                        supervise::cluster_capacity(store)
                    })),
                    model: None,
                }
            }
        });
        self.apply_plan(plan)
    }

    /// A handoff: stop the execution if it still runs, then start a new
    /// native session in the same Spawn session, workspace and branch.
    fn handoff(&mut self, last: &Interrupted) -> Result<(), String> {
        let env = RevivalEnv {
            execution_id: &self.execution.id,
            engine: self.execution.engine.as_deref(),
            model_label: self.execution.model_label.as_deref(),
            commands: &self.row.commands,
            config: self.config,
            now_ms: self.now_ms,
            live: self.live(),
        };
        let plan = plan_handoff(&env, last, || self.handoff_prompt(last));
        self.apply_plan(plan)
    }

    fn apply_plan(&mut self, plan: RevivalPlan) -> Result<(), String> {
        match plan {
            RevivalPlan::Idle => Ok(()),
            RevivalPlan::HoldUntil(due) => {
                self.state.hold_until(due);
                Ok(())
            }
            RevivalPlan::Submit(planned) => self.submit(&planned.key, planned.action, planned.note),
        }
    }

    /// Submit one command as the recovery; the engine runs on under the disk
    /// floor, but no new execution starts there (the supervisor's own start
    /// excepted: someone must be able to act). A start or resume of a worker
    /// holding a contracted task opens with its contract's binding and where
    /// its context is ([`crate::deliver::under_held_contract`]).
    fn submit(&mut self, key: &str, action: CommandAction, note: &str) -> Result<(), String> {
        let starts = matches!(
            action,
            CommandAction::Start { .. } | CommandAction::Resume { .. }
        );
        if starts
            && self.monitor.below_floor()
            && self.row.session_id != supervise::SUPERVISOR_SESSION
        {
            self.lines.push(format!(
                "recover: {} held ({key}): free disk is under SPAWN_DISK_FLOOR_GB",
                self.row.session_id
            ));
            return Ok(());
        }
        // A worker holding a contracted task is revived under its contract
        // as it is now: the start's hook holds the text to it.
        let action = crate::deliver::under_held_contract(self.store, &self.row.session_id, action)?;
        let admitted =
            match crate::admission::admit_revival(self.store, &self.row.session_id, &action) {
                Ok(admitted) => admitted,
                Err(blocked) => {
                    self.lines
                        .push(format!("recover: {} {key}: {blocked}", self.row.session_id));
                    return Ok(());
                }
            };
        let submission = spawn_core::command::Submission {
            agent_id: AgentId::new(&self.row.agent_id).map_err(|error| error.to_string())?,
            session_id: SessionId::new(&self.row.session_id).map_err(|error| error.to_string())?,
            idempotency_key: IdempotencyKey::new(key).map_err(|error| error.to_string())?,
            action,
        };
        let principal = Principal::new(RECOVERER).map_err(|error| error.to_string())?;
        // Under the locks of its sessions' missions: a session whose task
        // went to a node meanwhile (AR-5C) is not revived here.
        let submitted = if let Some(adm) = &admitted {
            match crate::admission::execute_outbound_guarded(self.store, adm, |_| {
                let sent = self
                    .store
                    .session_local_submit(&principal, &submission)
                    .map_err(|error| format!("{key}: {error}"))?;
                let queued = sent.is_some();
                Ok(crate::admission::OutboundOutcome::fence_completed(
                    sent, queued, key,
                ))
            }) {
                Ok(sent) => sent,
                Err(blocked) => {
                    self.lines
                        .push(format!("recover: {} {key}: {blocked}", self.row.session_id));
                    return Ok(());
                }
            }
        } else {
            self.store
                .session_local_submit(&principal, &submission)
                .map_err(|error| format!("{key}: {error}"))?
        };
        if submitted.is_none() {
            self.lines.push(format!(
                "recover: {} {key}: not sent, the session holds a task delivered to a node",
                self.row.session_id
            ));
            return Ok(());
        }
        self.lines
            .push(format!("recover: {} {key}: {note}", self.row.session_id));
        Ok(())
    }
}

/// The prompt of a resume of `session`'s execution `execution_id` after
/// `last`: the interruption and that the work is where it was left; the
/// supervisor's also ends with the cluster's capacity (`capacity`, read
/// only, never part of its charter), as its handoff does.
pub(super) fn resume_prompt(
    session: &str,
    execution_id: &str,
    last: &Interrupted,
    capacity: impl FnOnce() -> String,
) -> String {
    supervise::resume_with_capacity(session, resume_text_for(execution_id, last), capacity)
}
