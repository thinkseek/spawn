//! Recovery step execution: per-session pass, interruption/clear recording, wait clearing, and revival submission.

use std::collections::BTreeMap;
use std::path::Path as FsPath;

use serde_json::{Map, Value, json};
use spawn_core::command::CommandAction;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::TerminalHost;
use spawn_postgres::PostgresStore;

use super::facts::{
    Candidate, CauseExt, Config, Credentials, End, Executed, Execution, Facts, FactsRow,
    Interrupted, Outage, PathExt, Recorded, Recovery, RecoverySchedule, SentOutcome, ToolFailure,
    Turn, boot_id, credentials_path,
};
use super::plan::{
    Fact, RevivalEnv, RevivalPlan, classify, disk_cleared, effective_floor_bytes, key, model_due,
    model_resumes, moved_evidence, pending, plan_auth_retry, plan_handoff, plan_retry_action,
    refused, resume_due, resume_failed, retry_at, schedule_for_path, server_gone, stop_fact,
    stopped_path, way,
};
use super::prompts::{input_text_for, resume_text_for};
use super::{Cause, KEY_PREFIX, Path, RECOVERER};
use crate::deliver::Work;
use crate::{deliver, disk, supervise};

pub(crate) struct World<'a> {
    pub(crate) store: &'a PostgresStore,
    pub(crate) work: &'a Work,
    pub(crate) terminals: &'a dyn TerminalHost,
    pub(crate) monitor: &'a disk::Monitor,
    pub(crate) root: Option<&'a FsPath>,
    pub(crate) config: &'a Config,
    pub(crate) now_ms: i64,
    pub(crate) spawn: &'a str,
}

pub(super) struct One<'a> {
    pub(super) state: &'a mut Recovery,
    pub(super) store: &'a PostgresStore,
    pub(super) work: &'a Work,
    pub(super) terminals: &'a dyn TerminalHost,
    pub(super) monitor: &'a disk::Monitor,
    pub(super) root: Option<&'a FsPath>,
    pub(super) config: &'a Config,
    pub(super) now_ms: i64,
    pub(super) spawn: &'a str,
    pub(super) row: &'a FactsRow,
    pub(super) execution: &'a Execution,
    pub(super) records: Vec<Recorded>,
    pub(super) residents: &'a BTreeMap<String, String>,
    pub(super) retired: &'a [String],
    pub(super) lines: Vec<String>,
}

#[derive(Clone)]
struct DiskSample {
    reading: disk::Reading,
    floor: u64,
}

fn push_exit_signal(ev: &mut Map<String, Value>, end: &End) {
    if let Some(code) = end.exit_code {
        ev.insert("exit_code".to_string(), json!(code));
    }
    if let Some(sig) = end.signal {
        ev.insert("signal".to_string(), json!(sig));
    }
}

fn push_disk_sample(ev: &mut Map<String, Value>, reading: &disk::Reading, floor: u64, now_ms: i64) {
    ev.insert(
        "path".to_string(),
        json!(reading.place.path.display().to_string()),
    );
    ev.insert("free_bytes".to_string(), json!(reading.free));
    ev.insert("floor_bytes".to_string(), json!(floor));
    ev.insert("read_at_ms".to_string(), json!(now_ms));
}

pub(super) fn resume_prompt(
    session: &str,
    execution_id: &str,
    last: &Interrupted,
    capacity: impl FnOnce() -> String,
) -> String {
    supervise::resume_with_capacity(session, resume_text_for(execution_id, last), capacity)
}

impl One<'_> {
    #[cfg(test)]
    pub(super) fn input_text(last: &Interrupted) -> String {
        input_text_for(last)
    }

    pub(super) fn run(&mut self, outage: Option<&Outage>) -> Result<(), String> {
        if let Some(o) = outage
            && self.execution.started_at_ms < o.from_ms
            && self
                .execution
                .end()
                .is_none_or(|e| e.ended_at_ms > o.from_ms)
            && !self.interruptions().iter().any(|r| {
                r.cause == Cause::DatabaseUnavailable
                    && r.evidence["from_ms"].as_i64() == Some(o.from_ms)
            })
        {
            self.interrupt_outage(o)?;
        }
        if let Some(fact) = pending(
            &self.records,
            &self.row.turns,
            &self.row.failed_tools,
            self.execution,
            &self.row.stops,
            &self.row.commands,
        ) {
            match fact {
                Fact::Turn { turn, cause } => self.interrupt_turn(&turn, cause)?,
                Fact::Tool { tool, cause } => self.interrupt_tool(&tool, cause)?,
                Fact::End(end) => self.interrupt_end(&end)?,
            }
        }
        if reassigned_away(&self.row.session_id, self.work) {
            return Ok(());
        }
        let Some(last) = self.interruptions().last().copied().cloned() else {
            return Ok(());
        };
        match last.effective_path() {
            Path::Final => Ok(()),
            Path::Wait => self.wait_path(&last),
            Path::Resume | Path::Handoff => self.revive(&last, false),
        }
    }

    fn interruptions(&self) -> Vec<&Interrupted> {
        self.records
            .iter()
            .filter_map(|r| match r {
                Recorded::Interrupted(i) => Some(i),
                Recorded::Cleared { .. } => None,
            })
            .collect()
    }

    fn cleared_after(&self, rec: &Interrupted) -> bool {
        self.records
            .iter()
            .any(|l| matches!(l, Recorded::Cleared { event_id, .. } if *event_id > rec.event_id))
    }

    fn disk_sample(&self) -> Option<DiskSample> {
        let mounted = self
            .execution
            .workspace
            .as_deref()
            .map(|w| std::path::PathBuf::from(w.split_once(':').map_or(w, |(_, p)| p)))
            .filter(|p| p.exists());
        let path = mounted.or_else(|| self.root.map(FsPath::to_path_buf))?;
        let measured = disk::space(&path).ok()?;
        let floor = effective_floor_bytes(
            self.monitor.thresholds(),
            (measured.total > 0).then_some(measured.total),
        );
        Some(DiskSample {
            reading: disk::Reading {
                place: disk::Place {
                    label: "workspace",
                    path,
                },
                free: measured.free,
            },
            floor,
        })
    }

    fn died_young(e: &Executed) -> bool {
        resume_failed(
            e.ended_at_ms.map(|end| end.saturating_sub(e.started_at_ms)),
            e.progress,
        )
    }

    fn failures_in_a_row(&self) -> u32 {
        let healthy = self
            .row
            .executions
            .iter()
            .filter(|e| !Self::died_young(e))
            .map(|e| e.started_at_ms)
            .max()
            .unwrap_or(0);
        let resumes = u32::try_from(
            self.row
                .executions
                .iter()
                .filter(|e| {
                    e.started_at_ms > healthy
                        && e.key.starts_with(KEY_PREFIX)
                        && Self::died_young(e)
                })
                .count(),
        )
        .unwrap_or(u32::MAX);
        let cmds = self.interruptions().last().copied().map_or(0, |last| {
            let pfx = key(&self.execution.id, last.attempt);
            u32::try_from(
                self.row
                    .commands
                    .iter()
                    .filter(|s| {
                        s.key.starts_with(&pfx)
                            && s.outcome.is_failed()
                            && s.key.starts_with(KEY_PREFIX)
                    })
                    .count(),
            )
            .unwrap_or(u32::MAX)
        });
        resumes.saturating_add(cmds)
    }

    fn resume_due_now(&self) -> i64 {
        let last_fail = self
            .row
            .executions
            .iter()
            .filter(|e| e.key.starts_with(KEY_PREFIX) && Self::died_young(e))
            .filter_map(|e| e.ended_at_ms)
            .max();
        resume_due(
            self.config.resume_backoff,
            self.failures_in_a_row(),
            last_fail,
            self.now_ms,
        )
    }

    fn revival_env(&self) -> RevivalEnv<'_> {
        RevivalEnv {
            execution_id: &self.execution.id,
            engine: self.execution.engine.as_deref(),
            model_label: self.execution.model_label.as_deref(),
            commands: &self.row.commands,
            config: self.config,
            now_ms: self.now_ms,
            live: self.execution.is_live(),
        }
    }

    fn record(
        &mut self,
        cause: Cause,
        evidence: Map<String, Value>,
        fact_event_id: i64,
        schedule: RecoverySchedule,
        note: &str,
    ) -> Result<Interrupted, String> {
        let attempt = u32::try_from(self.interruptions().len())
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        let (path, ev) = (schedule.path(), Value::Object(evidence));
        let event_id = self
            .store
            .host_record(&json!({
                "type": "execution.interrupted", "agent_id": self.row.agent_id,
                "session_id": self.row.session_id, "execution_id": self.execution.id,
                "cause": cause.name(), "evidence": &ev, "path": path.name(),
                "attempt": attempt, "due_ms": schedule.due_ms(), "fact_event_id": fact_event_id,
            }))
            .map_err(|e| format!("execution.interrupted: {e}"))?;
        self.lines.push(format!(
            "recover: {} {} of execution {} (attempt {attempt}, {}): {note}",
            self.row.session_id,
            cause.name(),
            self.execution.id,
            path.name()
        ));
        let rec = Interrupted {
            event_id,
            at_ms: self.now_ms,
            cause,
            schedule: super::facts::RecordedSchedule::Explicit(schedule),
            attempt,
            fact_event_id,
            evidence: ev,
        };
        self.records.push(Recorded::Interrupted(rec.clone()));
        Ok(rec)
    }

    fn clear(&mut self, record: &Interrupted, evidence: Map<String, Value>) -> Result<(), String> {
        let wait_start = self
            .interruptions()
            .iter()
            .rev()
            .take_while(|o| o.explicit_path() == Some(Path::Wait))
            .last()
            .map_or(record.at_ms, |f| f.at_ms);
        let waited = self.now_ms.saturating_sub(wait_start);
        let event_id = self
            .store
            .host_record(&json!({
                "type": "execution.cleared", "execution_id": self.execution.id,
                "session_id": self.row.session_id, "cause": record.cause.name(),
                "evidence": Value::Object(evidence), "waited_ms": waited,
            }))
            .map_err(|e| format!("execution.cleared: {e}"))?;
        self.lines.push(format!(
            "recover: {} {} cleared after {} s",
            self.row.session_id,
            record.cause.name(),
            waited / 1000
        ));
        self.records.push(Recorded::Cleared {
            event_id,
            at_ms: self.now_ms,
        });
        Ok(())
    }

    fn interrupt_outage(&mut self, outage: &Outage) -> Result<(), String> {
        let mut ev = outage.evidence();
        if let Some(end) = self.execution.end() {
            push_exit_signal(&mut ev, end);
        }
        let explained = self
            .row
            .progress
            .event_id
            .max(self.interruptions().last().map_or(0, |r| r.fact_event_id));
        let rec = self.record(
            Cause::DatabaseUnavailable,
            ev,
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
        cleared.insert("checkpoint".to_string(), json!(self.row.head));
        self.clear(&rec, cleared)
    }

    fn interrupt_turn(&mut self, turn: &Turn, cause: Cause) -> Result<(), String> {
        let mut ev = turn.evidence();
        let mut due = self.now_ms;
        match cause {
            Cause::ModelUnavailable => {
                let at = turn.at_ms.max(self.now_ms);
                let named = retry_at(&turn.text, at);
                if let Some(n) = named {
                    ev.insert("retry_at_ms".to_string(), json!(n));
                }
                let consec = u32::try_from(
                    self.interruptions()
                        .iter()
                        .rev()
                        .take_while(|r| r.cause == cause)
                        .count(),
                )
                .unwrap_or(u32::MAX)
                .saturating_add(1);
                due = model_due(self.config.model_backoff, consec, at, named);
            }
            Cause::ModelAuth => {
                if let Some(path) = credentials_path() {
                    ev.insert(
                        "credentials".to_string(),
                        Credentials::read(&path).map_or_else(
                            || json!({"path": path, "mtime_ms": Value::Null, "size": Value::Null}),
                            |c| c.json(),
                        ),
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
        ev.append(&mut gains);
        self.record(
            cause,
            ev,
            turn.event_id,
            schedule_for_path(path, || due),
            "its turn failed with a model cause and its engine waits at its prompt",
        )?;
        Ok(())
    }

    fn interrupt_tool(&mut self, tool: &ToolFailure, cause: Cause) -> Result<(), String> {
        let mut ev = Map::new();
        ev.insert("event_id".to_string(), json!(tool.event_id));
        ev.insert(
            "text".to_string(),
            json!(deliver::one_line(&tool.text, 600)),
        );
        if let Some(s) = self.disk_sample() {
            push_disk_sample(&mut ev, &s.reading, s.floor, self.now_ms);
        }
        let (path, mut gains) = way(
            cause,
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
        );
        ev.append(&mut gains);
        self.record(
            cause,
            ev,
            tool.event_id,
            schedule_for_path(path, || self.now_ms),
            "its tool call failed on a full disk and its engine waits at its prompt",
        )?;
        Ok(())
    }

    fn interrupt_end(&mut self, end: &End) -> Result<(), String> {
        let disk = (end.exit_code.is_some_and(|c| c != 0) || end.signal.is_some())
            .then(|| self.disk_sample())
            .flatten();
        let below = disk.as_ref().filter(|s| s.reading.free < s.floor).cloned();
        let after = self.interruptions().last().map_or(0, |r| r.fact_event_id);
        let memory_ev = crate::envelope::parse_memory_limit_evidence(end.evidence.as_deref());
        let facts = Facts {
            end: Some(end),
            stop: stop_fact(&self.row.stops, &self.row.session_id, self.work),
            over_budget: self.row.over_budget.as_ref(),
            memory: memory_ev.as_ref(),
            terminal_server_gone: server_gone(
                self.execution.terminal_server.as_ref(),
                self.execution.started_at_ms,
                self.terminals.server(),
            ),
            disk: below.as_ref().map(|s| &s.reading),
            outage: None,
            retired: self.retired.contains(&self.row.session_id),
            model_error: refused(
                &self.row.turns,
                self.row.progress.event_id,
                after,
                Some(end.event_id),
            ),
        };
        let cause = classify(&facts);
        let mut ev = self.end_evidence(cause, end, &facts, below.as_ref().map(|s| s.floor));
        let (path, mut gains) = stopped_path(
            cause,
            facts.task_cancelled(),
            self.row.native_session_id.is_some(),
            self.failures_in_a_row(),
        );
        ev.append(&mut gains);
        let due = if path == Path::Wait {
            self.now_ms
        } else {
            self.resume_due_now()
        };
        self.record(
            cause,
            ev,
            end.event_id,
            schedule_for_path(path, || due),
            "its execution ended",
        )?;
        Ok(())
    }

    fn end_evidence(
        &self,
        cause: Cause,
        end: &End,
        facts: &Facts<'_>,
        floor: Option<u64>,
    ) -> Map<String, Value> {
        let mut ev = Map::new();
        match cause {
            Cause::Stopped => {
                if let Some(sf) = &facts.stop {
                    ev.insert("command_id".to_string(), json!(sf.stop.command_id));
                    ev.insert("principal".to_string(), json!(sf.stop.principal));
                    ev.insert("command".to_string(), json!(sf.stop.action));
                }
                if facts.retired {
                    ev.insert("retired".to_string(), json!(true));
                }
                if facts.task_cancelled() {
                    ev.insert("task_cancelled".to_string(), json!(true));
                }
            }
            Cause::Restarted | Cause::Reassigned => {
                if let Some(sf) = &facts.stop {
                    moved_evidence(sf, &mut ev);
                }
            }
            Cause::Budget => {
                if let Some(o) = facts.over_budget {
                    ev.insert("event_id".to_string(), o["event_id"].clone());
                    ev.insert("budget".to_string(), o["record"]["budget"].clone());
                    ev.insert("task".to_string(), o["record"]["id"].clone());
                }
            }
            Cause::MemoryLimit => {
                if let Some(m) = facts.memory {
                    for k in ["scope", "memory_max", "oom_kills"] {
                        ev.insert(k.to_string(), m[k].clone());
                    }
                    if let Some(peak) = m.get("memory_peak").filter(|v| v.is_number()) {
                        ev.insert("memory_peak".to_string(), peak.clone());
                    }
                }
            }
            Cause::HostRestart => {
                ev.insert("terminal_server".to_string(), json!("gone"));
                ev.insert("loop_started_at_ms".to_string(), json!(self.now_ms));
                ev.insert("boot_id".to_string(), json!(boot_id()));
                ev.insert(
                    "earlier_boot_id".to_string(),
                    json!(self.state.earlier_boot_id()),
                );
            }
            Cause::DiskFull => {
                if let Some(r) = facts.disk {
                    push_disk_sample(
                        &mut ev,
                        r,
                        floor.unwrap_or_else(|| self.monitor.thresholds().floor),
                        self.now_ms,
                    );
                }
                push_exit_signal(&mut ev, end);
            }
            Cause::Crashed => {
                push_exit_signal(&mut ev, end);
                if let Some(seen) = &end.evidence {
                    ev.insert("terminal".to_string(), json!(seen));
                }
                ev.insert("cause".to_string(), json!(end.cause));
            }
            Cause::Exited => {
                ev.insert("exit_code".to_string(), json!(end.exit_code));
            }
            Cause::ModelError => {
                if let Some(turn) = facts.model_error {
                    ev = turn.evidence();
                }
                push_exit_signal(&mut ev, end);
            }
            Cause::ContextExhausted
            | Cause::ModelUnavailable
            | Cause::ModelAuth
            | Cause::DatabaseUnavailable => {}
        }
        ev
    }

    fn wait_path(&mut self, last: &Interrupted) -> Result<(), String> {
        if self.cleared_after(last) {
            return self.revive(last, true);
        }
        self.state.open_waits = true;
        match last.cause {
            Cause::ModelUnavailable => {
                if self.row.progress.event_id > last.fact_event_id {
                    let mut ev = Map::new();
                    ev.insert(
                        "answer_event_id".to_string(),
                        json!(self.row.progress.event_id),
                    );
                    ev.insert("answer_at_ms".to_string(), json!(self.row.progress.at_ms));
                    self.clear(last, ev)?;
                    return self.revive(last, true);
                }
                let k = key(&self.execution.id, last.attempt);
                let revived = self
                    .row
                    .commands
                    .iter()
                    .any(|s| s.key == k || s.key.starts_with(&format!("{k}-")));
                if let Some(end) = self.execution.end()
                    && !revived
                {
                    let resumes = model_resumes(&self.row.executions, &self.execution.id);
                    if resumes >= self.config.model_retries {
                        let mut ev = Map::new();
                        for f in ["event_id", "status", "error", "text"] {
                            ev.insert(f.to_string(), last.evidence[f].clone());
                        }
                        ev.insert("retries".to_string(), json!(self.config.model_retries));
                        ev.insert("resumes".to_string(), json!(resumes));
                        push_exit_signal(&mut ev, end);
                        self.record(
                            Cause::ModelUnavailable,
                            ev,
                            end.event_id.max(last.fact_event_id),
                            RecoverySchedule::Final,
                            "its engine ended on a transient model error again and its retries are spent",
                        )?;
                        return Ok(());
                    }
                }
                self.revive(last, false)
            }
            Cause::ModelAuth => {
                if let Some(changed) = self.credentials_changed(last) {
                    self.clear(last, changed)?;
                    return self.revive(last, true);
                }
                let plan = plan_auth_retry(
                    &self.revival_env(),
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
            Cause::DiskFull => {
                if self.probe_due(last)
                    && let Some(s) = self.disk_sample()
                    && disk_cleared(s.reading.free, s.floor)
                {
                    let mut ev = Map::new();
                    push_disk_sample(&mut ev, &s.reading, s.floor, self.now_ms);
                    self.clear(last, ev)?;
                    return self.revive(last, true);
                }
                Ok(())
            }
            Cause::DatabaseUnavailable => self.revive(last, true),
            _ => Ok(()),
        }
    }

    fn probe_due(&mut self, last: &Interrupted) -> bool {
        let k = format!(
            "{}:{}:{}",
            self.row.session_id, self.execution.id, last.attempt
        );
        match self.state.probes.get(&k) {
            Some(&at) if self.now_ms.saturating_sub(at) < self.config.probe => false,
            _ => {
                self.state.probes.insert(k, self.now_ms);
                true
            }
        }
    }

    fn credentials_changed(&mut self, last: &Interrupted) -> Option<Map<String, Value>> {
        let recorded = &last.evidence["credentials"];
        let path = recorded["path"]
            .as_str()
            .map(str::to_string)
            .or_else(credentials_path)?;
        if !self.probe_due(last) {
            return None;
        }
        let now = Credentials::read(&path)?;
        let was = (recorded["mtime_ms"].as_i64(), recorded["size"].as_u64());
        if was == (Some(now.mtime_ms), Some(now.size)) {
            return None;
        }
        let mut ev = Map::new();
        ev.insert("credentials".to_string(), now.json());
        ev.insert("was".to_string(), json!({"mtime_ms": was.0, "size": was.1}));
        Some(ev)
    }

    fn runner_gone(&self) -> bool {
        let (Ok(id), Ok(ws)) = (
            spawn_core::id::ExecutionId::new(self.execution.id.as_str()),
            spawn_core::id::WorkspaceId::new(self.execution.workspace.as_deref().unwrap_or("0:/")),
        ) else {
            return false;
        };
        matches!(
            self.terminals
                .runner(&spawn_core::id::TerminalName::for_execution(&id), &ws),
            Ok(spawn_core::port::Runner::Gone | spawn_core::port::Runner::Untracked(_))
        )
    }

    fn revive(&mut self, last: &Interrupted, cleared: bool) -> Result<(), String> {
        if last.cause.path() == Path::Handoff || last.explicit_path() == Some(Path::Handoff) {
            let plan = plan_handoff(&self.revival_env(), last, || self.handoff_prompt(last));
            return self.apply_plan(plan);
        }
        let k = key(&self.execution.id, last.attempt);
        if let Some(sent) = self.row.commands.iter().find(|s| s.key == k) {
            return match sent.outcome {
                SentOutcome::Pending
                | SentOutcome::Cancelled { .. }
                | SentOutcome::Succeeded { .. } => Ok(()),
                SentOutcome::Failed { .. } => {
                    let (exec_id, sess, store, live) = (
                        &self.execution.id,
                        self.row.session_id.as_str(),
                        self.store,
                        self.execution.is_live(),
                    );
                    let plan =
                        plan_retry_action(&self.row.commands, self.config, self.now_ms, &k, || {
                            if live {
                                CommandAction::Input {
                                    text: input_text_for(last),
                                    tags: Vec::new(),
                                }
                            } else {
                                CommandAction::Resume {
                                    prompt: Some(resume_prompt(sess, exec_id, last, || {
                                        supervise::cluster_capacity(store)
                                    })),
                                    model: None,
                                }
                            }
                        });
                    self.apply_plan(plan)
                }
            };
        }
        let due = if cleared {
            self.now_ms
        } else {
            last.due_ms().unwrap_or(self.now_ms)
        };
        if self.now_ms < due {
            self.state.hold_until(due);
            return Ok(());
        }
        if last.cause.path() == Path::Wait && !cleared && last.cause != Cause::ModelUnavailable {
            return Ok(());
        }
        if self.execution.is_live() {
            if last.cause == Cause::DatabaseUnavailable
                || (last.cause == Cause::ModelUnavailable && self.runner_gone())
            {
                return Ok(());
            }
            self.submit(
                &k,
                CommandAction::Input {
                    text: input_text_for(last),
                    tags: Vec::new(),
                },
                "nudging the engine at its prompt",
            )
        } else {
            self.submit(
                &k,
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

    fn apply_plan(&mut self, plan: RevivalPlan) -> Result<(), String> {
        match plan {
            RevivalPlan::Idle => Ok(()),
            RevivalPlan::HoldUntil(due) => {
                self.state.hold_until(due);
                Ok(())
            }
            RevivalPlan::Submit(p) => self.submit(&p.key, p.action, p.note),
        }
    }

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
        let action = deliver::under_held_contract(self.store, &self.row.session_id, action)?;
        let admitted =
            match crate::admission::admit_revival(self.store, &self.row.session_id, &action) {
                Ok(a) => a,
                Err(blocked) => {
                    self.lines
                        .push(format!("recover: {} {key}: {blocked}", self.row.session_id));
                    return Ok(());
                }
            };
        let sub = spawn_core::command::Submission {
            agent_id: AgentId::new(&self.row.agent_id).map_err(|e| e.to_string())?,
            session_id: SessionId::new(&self.row.session_id).map_err(|e| e.to_string())?,
            idempotency_key: IdempotencyKey::new(key).map_err(|e| e.to_string())?,
            action,
        };
        let principal = Principal::new(RECOVERER).map_err(|e| e.to_string())?;
        let submitted = if let Some(adm) = &admitted {
            match crate::admission::execute_outbound_guarded(self.store, adm, |_| {
                let sent = self
                    .store
                    .session_local_submit(&principal, &sub)
                    .map_err(|e| format!("{key}: {e}"))?;
                Ok(crate::admission::OutboundOutcome::fence_completed(
                    sent,
                    sent.is_some(),
                    key,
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
                .session_local_submit(&principal, &sub)
                .map_err(|e| format!("{key}: {e}"))?
        };
        if submitted.is_none() {
            self.lines.push(format!(
                "recover: {} {key}: not sent, the session holds a task delivered to a node",
                self.row.session_id
            ));
        } else {
            self.lines
                .push(format!("recover: {} {key}: {note}", self.row.session_id));
        }
        Ok(())
    }
}

pub(crate) fn step(state: &mut Recovery, world: &World<'_>) -> Result<Vec<String>, String> {
    let World {
        store,
        work,
        terminals,
        monitor,
        root,
        config,
        now_ms,
        spawn,
    } = *world;
    let mut lines = Vec::new();
    state.open_waits = false;
    state.pending_due = None;
    state.record_start(store, now_ms)?;
    let outage = state.clearing(now_ms);
    let sessions: Vec<Candidate> =
        serde_json::from_value(store.recovery_sessions().map_err(|e| e.to_string())?)
            .map_err(|e| format!("recovery sessions: {e}"))?;
    let residents: BTreeMap<String, String> = store
        .residents_to_keep()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|r| !r.remote)
        .map(|r| (r.session_id, r.charter))
        .collect();
    let retired: Vec<String> = store
        .retired_residents()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    let rows = sessions.into_iter().filter_map(
        |Candidate {
             session_id,
             agent_id,
         }| {
            kept(&agent_id, &session_id, work, &residents).then(|| {
                let fetched = SessionId::new(&session_id)
                    .map_err(|e| e.to_string())
                    .and_then(|id| store.recovery_facts(&id).map_err(|e| e.to_string()));
                (session_id, fetched)
            })
        },
    );
    visit_pass_rows(rows, &mut lines, |row| {
        let Some(execution) = row.execution.as_ref() else {
            return Ok(Vec::new());
        };
        let records = row.records.clone();
        let mut one = One {
            state,
            store,
            work,
            terminals,
            monitor,
            root,
            config,
            now_ms,
            spawn,
            row: &row,
            execution,
            records,
            residents: &residents,
            retired: &retired,
            lines: Vec::new(),
        };
        one.run(outage.as_ref())?;
        Ok(one.lines)
    })?;
    if outage.is_some() {
        state.outage = None;
    }
    Ok(lines)
}

fn redact_delimited_after(text: &str, marker: &str, open: char, close: char, repl: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(pos) = rest.find(marker) {
        let pfx = pos + marker.len();
        out.push_str(&rest[..pfx]);
        let after = &rest[pfx..];
        if let Some(after_open) = after.strip_prefix(open) {
            let (mut esc, mut end_idx) = (false, None);
            for (idx, ch) in after_open.char_indices() {
                if esc {
                    esc = false;
                } else if open == '"' && ch == '\\' {
                    esc = true;
                } else if ch == close {
                    end_idx = Some(idx + ch.len_utf8());
                    break;
                }
            }
            if let Some(end) = end_idx {
                out.push_str(repl);
                rest = &after_open[end..];
                continue;
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(super) fn visit_pass_rows<I>(
    rows: I,
    lines: &mut Vec<String>,
    mut on_row: impl FnMut(FactsRow) -> Result<Vec<String>, String>,
) -> Result<(), String>
where
    I: IntoIterator<Item = (String, Result<Value, String>)>,
{
    for (session, facts_result) in rows {
        let facts = facts_result?;
        let row: FactsRow = match serde_json::from_value(facts) {
            Ok(r) => r,
            Err(e) => {
                let mut s = e.to_string();
                for (m, o, c, r) in [
                    ("unknown variant ", '`', '`', "`<redacted>`"),
                    ("unexpected recovery record type ", '`', '`', "`<redacted>`"),
                    ("unknown field ", '`', '`', "`<redacted>`"),
                    ("string ", '"', '"', "\"<redacted>\""),
                ] {
                    s = redact_delimited_after(&s, m, o, c, r);
                }
                lines.push(format!(
                    "recover: skipping {session}: malformed recovery facts ({})",
                    deliver::one_line(&s, 200)
                ));
                continue;
            }
        };
        lines.extend(on_row(row)?);
    }
    Ok(())
}

pub(super) fn kept(
    agent: &str,
    session: &str,
    work: &Work,
    residents: &BTreeMap<String, String>,
) -> bool {
    session == supervise::SUPERVISOR_SESSION
        || residents.contains_key(session)
        || (agent.starts_with("agent_worker_")
            && (work.tasks.iter().any(|t| {
                t.session_id == session && t.state == TaskState::Delivered && t.remote_job.is_none()
            }) || reassigned_away(session, work)))
}

pub(super) fn reassigned_away(session: &str, work: &Work) -> bool {
    work.tasks.iter().any(|t| {
        t.session_id == session
            && t.kind == "ephemeral"
            && t.reassigned_as.is_some()
            && t.remote_job.is_none()
    })
}
