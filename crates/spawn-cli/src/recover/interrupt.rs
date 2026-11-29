//! Recording a fact's interruption, and the clear of a wait.

use serde_json::{Map, Value, json};

use super::classify::{classify, moved_evidence, retry_at, server_gone, stop_fact};
use super::credentials::{Credentials, credentials_path};
use super::facts::{End, Facts, Outage, ToolFailure, Turn};
use super::names::{CauseExt, PathExt};
use super::one::One;
use super::pending::Fact;
use super::plan::schedule_for_path;
use super::records::{Interrupted, Recorded, RecordedSchedule, RecoverySchedule};
use super::schedule::{model_due, stopped_path, way};
use super::state::boot_id;
use super::{Cause, Path};

impl One<'_> {
    /// Record one interruption of the execution: once, with its cause, its
    /// evidence, and its coupled `(path, due_ms)` schedule.
    pub(super) fn record(
        &mut self,
        cause: Cause,
        evidence: Map<String, Value>,
        fact_event_id: i64,
        schedule: RecoverySchedule,
        note: &str,
    ) -> Result<Interrupted, String> {
        let execution_id = self.execution.id.as_str();
        let attempt = u32::try_from(self.interruptions().len())
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        let path = schedule.path();
        let due_ms = schedule.due_ms();
        let evidence_val = Value::Object(evidence);
        let record = json!({
            "type": "execution.interrupted",
            "agent_id": self.row.agent_id,
            "session_id": self.row.session_id,
            "execution_id": execution_id,
            "cause": cause.name(),
            "evidence": &evidence_val,
            "path": path.name(),
            "attempt": attempt,
            "due_ms": due_ms,
            "fact_event_id": fact_event_id,
        });
        let event_id = self
            .store
            .host_record(&record)
            .map_err(|error| format!("execution.interrupted: {error}"))?;
        self.lines.push(format!(
            "recover: {} {} of execution {execution_id} (attempt {attempt}, {}): {note}",
            self.row.session_id,
            cause.name(),
            path.name()
        ));
        let interrupted = Interrupted {
            event_id,
            at_ms: self.now_ms,
            cause,
            schedule: RecordedSchedule::Explicit(schedule),
            attempt,
            fact_event_id,
            evidence: evidence_val,
        };
        self.records
            .push(Recorded::Interrupted(interrupted.clone()));
        Ok(interrupted)
    }

    /// Record the clear of the wait `record` opened.
    pub(super) fn clear(
        &mut self,
        record: &Interrupted,
        evidence: Map<String, Value>,
    ) -> Result<(), String> {
        let wait_start = self
            .interruptions()
            .iter()
            .rev()
            .take_while(|older| older.explicit_path() == Some(Path::Wait))
            .last()
            .map_or(record.at_ms, |first| first.at_ms);
        let cleared = json!({
            "type": "execution.cleared",
            "execution_id": self.execution.id,
            "session_id": self.row.session_id,
            "cause": record.cause.name(),
            "evidence": Value::Object(evidence),
            "waited_ms": self.now_ms.saturating_sub(wait_start),
        });
        let event_id = self
            .store
            .host_record(&cleared)
            .map_err(|error| format!("execution.cleared: {error}"))?;
        self.lines.push(format!(
            "recover: {} {cause_name} cleared after {} s",
            self.row.session_id,
            self.now_ms.saturating_sub(wait_start) / 1000,
            cause_name = record.cause.name()
        ));
        self.records.push(Recorded::Cleared {
            event_id,
            at_ms: self.now_ms,
        });
        Ok(())
    }

    // --- recording a fact's interruption ----------------------------------

    /// The interruption an outage makes for an execution that lived through
    /// it, and its clear: the pass that reads this reached the database.
    pub(super) fn interrupt_outage(&mut self, outage: &Outage) -> Result<(), String> {
        let mut evidence = outage.evidence();
        if let Some(end) = self.execution.end() {
            if let Some(code) = end.exit_code {
                evidence.insert("exit_code".to_string(), json!(code));
            }
            if let Some(signal) = end.signal {
                evidence.insert("signal".to_string(), json!(signal));
            }
        }
        // What the log already knew of the execution is explained by this
        // record: the next fact it waits for is the one after it.
        let explained = self.row.progress.event_id.max(
            self.interruptions()
                .last()
                .map_or(0, |record| record.fact_event_id),
        );
        let record = self.record(
            Cause::DatabaseUnavailable,
            evidence,
            explained,
            RecoverySchedule::Wait {
                due_ms: outage.to_ms,
            },
            "the loop could not reach its database while the execution ran",
        )?;
        let mut cleared = Map::new();
        cleared.insert("from_ms".to_string(), json!(outage.from_ms));
        cleared.insert("to_ms".to_string(), json!(outage.to_ms));
        cleared.insert("failed_passes".to_string(), json!(outage.failed_passes));
        cleared.insert("read_at_ms".to_string(), json!(self.now_ms));
        cleared.insert(
            "checkpoint".to_string(),
            self.row.head.clone().map_or(Value::Null, Value::String),
        );
        self.clear(&record, cleared)
    }

    /// The interruption a fact makes.
    pub(super) fn interrupt(&mut self, fact: Fact) -> Result<(), String> {
        match fact {
            Fact::Turn { turn, cause } => self.interrupt_turn(&turn, cause),
            Fact::Tool { tool, cause } => self.interrupt_tool(&tool, cause),
            Fact::End(end) => self.interrupt_end(&end),
        }
    }

    fn interrupt_turn(&mut self, turn: &Turn, cause: Cause) -> Result<(), String> {
        let mut evidence = turn.evidence();
        let mut due = self.now_ms;
        match cause {
            Cause::ModelUnavailable => {
                if let Some(named) = retry_at(&turn.text, turn.at_ms.max(self.now_ms)) {
                    evidence.insert("retry_at_ms".to_string(), json!(named));
                }
                let j = self.consecutive(cause).saturating_add(1);
                due = model_due(
                    self.config.model_backoff,
                    j,
                    turn.at_ms.max(self.now_ms),
                    retry_at(&turn.text, turn.at_ms.max(self.now_ms)),
                );
            }
            Cause::ModelAuth => {
                // The credentials file as the loop's environment names it:
                // a wait for a login clears when that file changes.
                if let Some(path) = credentials_path()
                    && let Some(credentials) = Credentials::read(&path)
                {
                    evidence.insert("credentials".to_string(), credentials.json());
                } else if let Some(path) = credentials_path() {
                    evidence.insert(
                        "credentials".to_string(),
                        json!({"path": path, "mtime_ms": Value::Null, "size": Value::Null}),
                    );
                }
                due = self.now_ms.saturating_add(self.config.auth_retry);
            }
            _ => {}
        }
        let (path, mut gains) = way(
            cause,
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
        );
        evidence.append(&mut gains);
        self.record(
            cause,
            evidence,
            turn.event_id,
            schedule_for_path(path, || due),
            "its turn failed with a model cause and its engine waits at its prompt",
        )?;
        Ok(())
    }

    /// The interruption a failed tool call makes: a full disk ends the turn
    /// and leaves the engine at its prompt, waiting for room. The wait is
    /// the disk's: every probe reads the free space again, and the clear is
    /// the reading at or above the floor.
    fn interrupt_tool(&mut self, tool: &ToolFailure, cause: Cause) -> Result<(), String> {
        let mut evidence = Map::new();
        evidence.insert("event_id".to_string(), json!(tool.event_id));
        evidence.insert(
            "text".to_string(),
            json!(crate::deliver::one_line(&tool.text, 600)),
        );
        // The reading the wait is told by, taken now; the clear takes a
        // fresh one every probe.
        if let Some(sample) = self.disk_sample() {
            evidence.insert(
                "path".to_string(),
                json!(sample.reading.place.path.display().to_string()),
            );
            evidence.insert("free_bytes".to_string(), json!(sample.reading.free));
            evidence.insert("floor_bytes".to_string(), json!(sample.floor));
            evidence.insert("read_at_ms".to_string(), json!(self.now_ms));
        }
        let (path, mut gains) = way(
            cause,
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
        );
        evidence.append(&mut gains);
        self.record(
            cause,
            evidence,
            tool.event_id,
            schedule_for_path(path, || self.now_ms),
            "its tool call failed on a full disk and its engine waits at its prompt",
        )?;
        Ok(())
    }

    fn interrupt_end(&mut self, end: &End) -> Result<(), String> {
        // The reading a full disk is told by is taken now: the workspace's
        // filesystem, as the engine found it.
        let disk = if end.exit_code.is_some_and(|code| code != 0) || end.signal.is_some() {
            self.disk_sample()
        } else {
            None
        };
        let below = disk
            .as_ref()
            .filter(|sample| sample.reading.free < sample.floor)
            .cloned();
        let stop = stop_fact(&self.row.stops, &self.row.session_id, self.work);
        let facts = Facts {
            end: Some(end),
            stop,
            over_budget: self.row.over_budget.as_ref(),
            memory: None,
            terminal_server_gone: server_gone(
                self.execution.terminal_server.as_ref(),
                self.execution.started_at_ms,
                self.terminals.server(),
            ),
            disk: below.as_ref().map(|sample| &sample.reading),
            outage: None,
            retired: self.retired.contains(&self.row.session_id),
            model_error: self.refused_turn(end),
        };
        let cause = classify(&facts);
        let disk_floor = below.as_ref().map(|sample| sample.floor);
        let mut evidence = self.end_evidence(cause, end, &facts, disk_floor);
        let (path, mut gains) = stopped_path(
            cause,
            facts.task_cancelled(),
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
        );
        evidence.append(&mut gains);
        let schedule = match path {
            Path::Final => RecoverySchedule::Final,
            Path::Resume => RecoverySchedule::Resume {
                due_ms: self.resume_due(),
            },
            Path::Handoff => RecoverySchedule::Handoff {
                due_ms: self.resume_due(),
            },
            Path::Wait => RecoverySchedule::Wait {
                due_ms: self.now_ms,
            },
        };
        self.record(
            cause,
            evidence,
            end.event_id,
            schedule,
            "its execution ended",
        )?;
        Ok(())
    }

    /// The evidence of an end's cause ([`classify`]): what the cause was
    /// told from, named field by field.
    fn end_evidence(
        &self,
        cause: Cause,
        end: &End,
        facts: &Facts<'_>,
        disk_floor: Option<u64>,
    ) -> Map<String, Value> {
        let mut evidence = Map::new();
        match cause {
            Cause::Stopped => {
                if let Some(stop_fact) = &facts.stop {
                    evidence.insert("command_id".to_string(), json!(stop_fact.stop.command_id));
                    evidence.insert("principal".to_string(), json!(stop_fact.stop.principal));
                    evidence.insert("command".to_string(), json!(stop_fact.stop.action));
                }
                if facts.retired {
                    evidence.insert("retired".to_string(), json!(true));
                }
                if facts.task_cancelled() {
                    evidence.insert("task_cancelled".to_string(), json!(true));
                }
            }
            Cause::Restarted | Cause::Reassigned => {
                if let Some(stop_fact) = &facts.stop {
                    moved_evidence(stop_fact, &mut evidence);
                }
            }
            Cause::Budget => {
                if let Some(over) = facts.over_budget {
                    evidence.insert("event_id".to_string(), over["event_id"].clone());
                    evidence.insert("budget".to_string(), over["record"]["budget"].clone());
                    evidence.insert("task".to_string(), over["record"]["id"].clone());
                }
            }
            Cause::MemoryLimit => {
                if let Some(memory) = facts.memory {
                    for key in ["scope", "memory_max", "oom_kills"] {
                        evidence.insert(key.to_string(), memory[key].clone());
                    }
                }
            }
            Cause::HostRestart => {
                evidence.insert("terminal_server".to_string(), json!("gone"));
                evidence.insert("loop_started_at_ms".to_string(), json!(self.now_ms));
                evidence.insert("boot_id".to_string(), json!(boot_id()));
                evidence.insert(
                    "earlier_boot_id".to_string(),
                    self.state
                        .earlier_boot_id()
                        .map_or(Value::Null, |id| json!(id)),
                );
            }
            Cause::DiskFull => {
                if let Some(reading) = facts.disk {
                    let floor = disk_floor.unwrap_or_else(|| self.monitor.thresholds().floor);
                    evidence.insert(
                        "path".to_string(),
                        json!(reading.place.path.display().to_string()),
                    );
                    evidence.insert("free_bytes".to_string(), json!(reading.free));
                    evidence.insert("floor_bytes".to_string(), json!(floor));
                    evidence.insert("read_at_ms".to_string(), json!(self.now_ms));
                }
                if let Some(code) = end.exit_code {
                    evidence.insert("exit_code".to_string(), json!(code));
                }
                if let Some(signal) = end.signal {
                    evidence.insert("signal".to_string(), json!(signal));
                }
            }
            Cause::Crashed => {
                if let Some(code) = end.exit_code {
                    evidence.insert("exit_code".to_string(), json!(code));
                }
                if let Some(signal) = end.signal {
                    evidence.insert("signal".to_string(), json!(signal));
                }
                if let Some(seen) = end.evidence.clone() {
                    evidence.insert("terminal".to_string(), json!(seen));
                }
                evidence.insert("cause".to_string(), json!(end.cause));
            }
            Cause::Exited => {
                evidence.insert(
                    "exit_code".to_string(),
                    end.exit_code.map_or(Value::Null, |code| json!(code)),
                );
            }
            Cause::ModelError => {
                if let Some(turn) = facts.model_error {
                    evidence = turn.evidence();
                }
                if let Some(code) = end.exit_code {
                    evidence.insert("exit_code".to_string(), json!(code));
                }
                if let Some(signal) = end.signal {
                    evidence.insert("signal".to_string(), json!(signal));
                }
            }
            Cause::ContextExhausted
            | Cause::ModelUnavailable
            | Cause::ModelAuth
            | Cause::DatabaseUnavailable => {}
        }
        evidence
    }
}
