//! The facts the Observer keeps for one session, folded from the log.

use std::collections::{BTreeMap, HashSet};

use super::SCREEN_STALE;
use super::judge::{ExecutionPhase, JudgeInput, TurnFact};
use crate::event::{BackgroundJobKind, CommandStep, EventKind, EventRecord, SessionSeq, Source};
use crate::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
use crate::screen::ScreenState;
use crate::time::Timestamp;

#[derive(Debug, Clone, Default)]
pub(super) struct Snapshot {
    engine: Option<String>,
    execution: Option<ExecutionId>,
    workspace: Option<WorkspaceId>,
    transcript: Option<String>,
    pub(super) phase: ExecutionPhase,
    open_tools: HashSet<String>,
    open_jobs: BTreeMap<String, (BackgroundJobKind, Timestamp)>,
    last_tool: Option<String>,
    permission_pending: bool,
    screen: Option<ScreenState>,
    screen_at: Option<Timestamp>,
    turn: Option<TurnFact>,
    last_error: Option<String>,
    pub(super) evidence_seq: SessionSeq,
    last_fact_at: Option<Timestamp>,
    progress_at: Option<Timestamp>,
    pub(super) progress_seq: SessionSeq,
}

impl Snapshot {
    fn note_times(&mut self, record: &EventRecord) {
        self.evidence_seq = record.session_seq;
        self.last_fact_at = Some(record.recorded_at);
        if record.event.source == Source::Claude
            || matches!(record.event.kind, EventKind::ExecutionStarted { .. })
        {
            self.progress_at = Some(record.recorded_at);
            self.progress_seq = record.session_seq;
        }
    }

    pub(super) fn note_seq(&mut self, record: &EventRecord) {
        self.evidence_seq = self.evidence_seq.max(record.session_seq);
    }

    fn tool_started(&mut self, tool_name: &str, tool_use_id: &str) {
        self.last_tool = Some(tool_name.to_string());
        self.open_tools.insert(tool_use_id.to_string());
    }

    fn tool_ended(&mut self, tool_use_id: &str, error: Option<&String>) {
        self.open_tools.remove(tool_use_id);
        self.last_error = error.cloned();
    }

    pub(super) fn apply(&mut self, record: &EventRecord) {
        if matches!(
            record.event.kind,
            EventKind::AgentQueueUpdated { .. } | EventKind::AgentObserved { .. }
        ) {
            return;
        }
        self.note_times(record);
        self.clear_stale_screen(record);
        self.apply_event(record);
    }

    fn clear_stale_screen(&mut self, record: &EventRecord) {
        if matches!(
            record.event.kind,
            EventKind::ToolStarted { .. }
                | EventKind::ToolCompleted { .. }
                | EventKind::ToolFailed { .. }
                | EventKind::TurnStopped { .. }
                | EventKind::TurnFailed { .. }
                | EventKind::MessageReceived {}
        ) {
            self.screen = None;
            self.permission_pending = false;
        }
    }

    fn apply_event(&mut self, record: &EventRecord) {
        match &record.event.kind {
            EventKind::ExecutionStarted {
                engine, workspace, ..
            } => self.started(engine, workspace, record.event.execution_id.as_ref()),
            EventKind::ExecutionEnded { .. }
                if record.event.execution_id.is_some()
                    && self.execution.is_some()
                    && record.event.execution_id != self.execution => {}
            EventKind::ExecutionEnded {
                cause, exit_code, ..
            } => {
                self.phase = ExecutionPhase::Ended {
                    cause: *cause,
                    exit_code: *exit_code,
                };
                self.open_tools.clear();
                self.open_jobs.clear();
                self.screen = None;
                self.permission_pending = false;
            }
            EventKind::ExecutionEndStalled { cause, .. }
                if self.phase.is_live()
                    && (record.event.execution_id.is_none()
                        || record.event.execution_id == self.execution) =>
            {
                self.phase = ExecutionPhase::EndStalled(*cause);
                self.screen = None;
                self.permission_pending = false;
            }
            EventKind::NativeSessionStarted {
                engine,
                transcript_path,
                ..
            } => {
                self.engine = Some(engine.clone());
                if let Some(path) = transcript_path {
                    self.transcript = Some(path.clone());
                }
            }
            EventKind::ToolStarted {
                tool_name,
                tool_use_id,
                ..
            } => self.tool_started(tool_name, tool_use_id),
            EventKind::ToolCompleted { tool_use_id, .. } => self.tool_ended(tool_use_id, None),
            EventKind::ToolFailed { tool_use_id, error } => {
                self.tool_ended(tool_use_id, Some(error));
            }
            EventKind::TurnStopped { .. } => {
                self.turn = Some(TurnFact::Stopped);
                self.last_error = None;
                self.open_tools.clear();
                if self.engine.as_deref() == Some("agy") {
                    self.open_jobs.clear();
                }
            }
            EventKind::JobStarted { .. } | EventKind::JobEnded { .. } => self.job(record),
            EventKind::TurnFailed { error, .. } => {
                self.turn = Some(TurnFact::Failed);
                self.last_error = Some(error.clone());
                self.open_tools.clear();
            }
            EventKind::ScreenObserved { state, .. } => {
                self.screen = Some(*state);
                self.screen_at = Some(record.recorded_at);
                if *state == ScreenState::Permission {
                    self.permission_pending = true;
                }
                if *state == ScreenState::Ready {
                    self.permission_pending = false;
                }
            }
            EventKind::MessageReceived {} => {
                self.turn = None;
                self.last_error = None;
            }
            EventKind::CommandStepped {
                step: CommandStep::Typed,
                ..
            } if self.screen == Some(ScreenState::Ready) => {
                self.screen = None;
                self.turn = None;
                self.last_error = None;
            }
            _ => {}
        }
    }

    fn job(&mut self, record: &EventRecord) {
        let same_execution =
            record.event.execution_id.is_none() || record.event.execution_id == self.execution;
        match &record.event.kind {
            EventKind::JobStarted { job_id, kind } if self.phase.is_live() && same_execution => {
                self.open_jobs
                    .insert(job_id.clone(), (*kind, record.recorded_at));
            }
            EventKind::JobEnded { job_id, .. } if same_execution => {
                self.open_jobs.remove(job_id);
            }
            _ => {}
        }
    }

    fn started(&mut self, engine: &str, workspace: &WorkspaceId, execution: Option<&ExecutionId>) {
        self.engine = Some(engine.to_string());
        self.workspace = Some(workspace.clone());
        self.execution = execution.cloned();
        self.phase = ExecutionPhase::Running;
        self.open_tools.clear();
        self.open_jobs.clear();
        self.permission_pending = false;
        self.screen = None;
        self.turn = None;
        self.last_error = None;
    }

    pub(super) fn transcript(&self) -> Option<(&WorkspaceId, &str)> {
        if !self.phase.is_live() {
            return None;
        }
        Some((self.workspace.as_ref()?, self.transcript.as_deref()?))
    }

    pub(super) fn input(
        &self,
        agent_id: &AgentId,
        session_id: &SessionId,
        now: Timestamp,
    ) -> JudgeInput {
        let stale = self
            .screen_at
            .is_none_or(|at| now.since(at) >= SCREEN_STALE);
        let screen = match self.screen {
            Some(ScreenState::Busy) if stale => None,
            other => other,
        };
        let since = |at: Timestamp| u64::try_from(now.since(at).as_millis()).unwrap_or(u64::MAX);
        JudgeInput {
            agent_id: agent_id.to_string(),
            session_id: session_id.to_string(),
            engine: self.engine.clone(),
            phase: self.phase,
            open_tools: self.open_tools.len(),
            open_jobs: self.open_jobs.len(),
            oldest_job_ms: self.open_jobs.values().map(|(_, at)| since(*at)).max(),
            last_tool: self.last_tool.clone(),
            permission_pending: self.permission_pending,
            screen,
            turn: self.turn,
            last_error: self.last_error.clone(),
            evidence_seq: self.evidence_seq,
            ambiguity: None,
            quiet_ms: self.last_fact_at.map(since),
            progress_ms: self.progress_at.map(since),
            task: None,
            screen_tail: None,
            reply: None,
            perpetual: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Snapshot;
    use crate::event::{
        BackgroundJobKind, CommandStep, EndCause, EventKind, EventRecord, GlobalPosition, JobEnd,
        ModelProfile, NewEvent, SessionSeq, Source,
    };
    use crate::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use crate::screen::ScreenState;
    use crate::time::Timestamp;

    fn ids() -> (AgentId, SessionId) {
        (
            AgentId::new("agent_w").expect("valid agent"),
            SessionId::new("session_w").expect("valid session"),
        )
    }

    fn exec(id: &str) -> Option<ExecutionId> {
        ExecutionId::new(id).ok()
    }

    fn apply_rec(
        snap: &mut Snapshot,
        n: u64,
        execution_id: Option<ExecutionId>,
        source: Source,
        kind: EventKind,
    ) {
        let (agent_id, session_id) = ids();
        snap.apply(&EventRecord {
            position: GlobalPosition(n),
            session_seq: SessionSeq(n),
            recorded_at: Timestamp(i64::try_from(n).expect("small") * 1_000),
            event: NewEvent {
                agent_id,
                session_id,
                execution_id,
                source,
                source_event_id: None,
                kind,
            },
        });
    }

    fn snap_input(snap: &Snapshot, at_ms: i64) -> super::JudgeInput {
        let (agent, session) = ids();
        snap.input(&agent, &session, Timestamp(at_ms))
    }

    fn last_error(kinds: Vec<(Source, EventKind)>) -> Option<String> {
        let mut snap = Snapshot::default();
        for (n, (source, kind)) in (1_u64..).zip(kinds) {
            apply_rec(&mut snap, n, exec("exec_1"), source, kind);
        }
        snap_input(&snap, 1_000_000).last_error
    }

    fn started_engine(engine: &str) -> (Source, EventKind) {
        (
            Source::Bridge,
            EventKind::ExecutionStarted {
                engine: engine.to_string(),
                workspace: WorkspaceId::new("w:/workspaces/w").expect("valid workspace"),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        )
    }

    fn started() -> (Source, EventKind) {
        started_engine("claude")
    }

    fn tool(id: &str) -> (Source, EventKind) {
        (
            Source::Claude,
            EventKind::ToolStarted {
                tool_name: "Bash".into(),
                tool_use_id: id.into(),
                summary: None,
                summary_whole: false,
            },
        )
    }

    fn tool_failed(id: &str) -> (Source, EventKind) {
        (
            Source::Claude,
            EventKind::ToolFailed {
                tool_use_id: id.into(),
                error: "exit status 101".into(),
            },
        )
    }

    fn tool_completed(id: &str) -> (Source, EventKind) {
        (
            Source::Claude,
            EventKind::ToolCompleted {
                tool_use_id: id.into(),
                duration_ms: None,
                output_preview: None,
            },
        )
    }

    fn turn_stopped() -> (Source, EventKind) {
        (
            Source::Claude,
            EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        )
    }

    fn turn_failed() -> (Source, EventKind) {
        (
            Source::Claude,
            EventKind::TurnFailed {
                error: "API Error: 529 overloaded".into(),
                status: Some(529),
                error_kind: Some("overloaded".into()),
            },
        )
    }

    #[test]
    fn a_failure_nothing_clean_followed_stays_the_latest_error() {
        assert_eq!(
            last_error(vec![started(), tool("t1"), tool_failed("t1")]).as_deref(),
            Some("exit status 101")
        );
        assert_eq!(
            last_error(vec![
                started(),
                tool("t1"),
                tool_completed("t1"),
                turn_failed()
            ])
            .as_deref(),
            Some("API Error: 529 overloaded")
        );
        assert_eq!(
            last_error(vec![
                started(),
                tool("t1"),
                tool_completed("t1"),
                tool("t2"),
                tool_failed("t2")
            ])
            .as_deref(),
            Some("exit status 101")
        );
    }

    #[test]
    fn a_tool_completed_after_a_failed_one_clears_the_error() {
        let mut kinds = vec![started(), tool("t1"), tool_failed("t1")];
        for n in 2..300 {
            let id = format!("t{n}");
            kinds.push(tool(&id));
            kinds.push(tool_completed(&id));
        }
        assert_eq!(last_error(kinds), None);
    }

    #[test]
    fn a_turn_stopped_after_a_failed_tool_clears_the_error() {
        assert_eq!(
            last_error(vec![
                started(),
                tool("t1"),
                tool_failed("t1"),
                turn_stopped()
            ]),
            None
        );
    }

    #[test]
    fn a_new_execution_clears_a_failed_turns_error() {
        assert_eq!(last_error(vec![started(), turn_failed(), started()]), None);
    }

    #[test]
    fn a_message_or_typed_input_clears_a_failed_turns_error() {
        assert_eq!(
            last_error(vec![
                started(),
                turn_failed(),
                (Source::Claude, EventKind::MessageReceived {})
            ]),
            None
        );
        let ready = (
            Source::Bridge,
            EventKind::ScreenObserved {
                state: ScreenState::Ready,
                evidence: "prompt".into(),
            },
        );
        let typed = (
            Source::Bridge,
            EventKind::CommandStepped {
                command_id: CommandId(2),
                step: CommandStep::Typed,
                workspace: None,
            },
        );
        assert_eq!(
            last_error(vec![started(), turn_failed(), ready, typed.clone()]),
            None
        );
        assert_eq!(
            last_error(vec![started(), turn_failed(), typed]).as_deref(),
            Some("API Error: 529 overloaded")
        );
    }

    #[test]
    fn agy_turn_stopped_clears_residual_open_jobs_while_claude_keeps_them() {
        let run = |engine: &str| {
            let mut snap = Snapshot::default();
            let ex = exec("exec_1");
            apply_rec(
                &mut snap,
                1,
                ex.clone(),
                Source::Bridge,
                started_engine(engine).1,
            );
            apply_rec(
                &mut snap,
                2,
                ex.clone(),
                Source::Claude,
                EventKind::JobStarted {
                    job_id: "job_1".into(),
                    kind: BackgroundJobKind::Bash,
                },
            );
            apply_rec(&mut snap, 3, ex.clone(), Source::Claude, turn_stopped().1);
            let before = snap_input(&snap, 10_000).open_jobs;
            apply_rec(
                &mut snap,
                4,
                ex,
                Source::Claude,
                EventKind::JobEnded {
                    job_id: "job_1".into(),
                    how: JobEnd::Completed,
                },
            );
            (before, snap_input(&snap, 12_000).open_jobs)
        };
        assert_eq!(
            run("agy"),
            (0, 0),
            "agy TurnStopped clears residual open_jobs"
        );
        assert_eq!(
            run("claude"),
            (1, 0),
            "Claude Code keeps open_jobs across TurnStopped until JobEnded"
        );
    }

    #[test]
    fn late_job_started_after_execution_ended_does_not_reopen_jobs() {
        let mut snap = Snapshot::default();
        let ex = exec("exec_1");
        apply_rec(&mut snap, 1, ex.clone(), Source::Bridge, started().1);
        apply_rec(
            &mut snap,
            2,
            ex.clone(),
            Source::Bridge,
            end(None, EndCause::Stopped, Some(0)).1,
        );
        apply_rec(
            &mut snap,
            3,
            ex,
            Source::Claude,
            EventKind::JobStarted {
                job_id: "late_job".into(),
                kind: BackgroundJobKind::Bash,
            },
        );
        assert_eq!(snap_input(&snap, 10_000).open_jobs, 0);
    }

    type Step = (Option<ExecutionId>, EventKind);

    fn start(id: &str) -> Step {
        (exec(id), started().1)
    }

    fn stall(id: Option<ExecutionId>, cause: EndCause) -> Step {
        (
            id,
            EventKind::ExecutionEndStalled {
                cause,
                exit_code: None,
                failures: 3,
                error: "checkpoint failed".into(),
            },
        )
    }

    fn end(id: Option<ExecutionId>, cause: EndCause, exit_code: Option<i32>) -> Step {
        (
            id,
            EventKind::ExecutionEnded {
                cause,
                exit_code,
                signal: None,
                evidence: None,
            },
        )
    }

    fn phase_after(steps: Vec<Step>) -> super::ExecutionPhase {
        let mut snap = Snapshot::default();
        for (n, (ex, kind)) in (1_u64..).zip(steps) {
            apply_rec(&mut snap, n, ex, Source::Bridge, kind);
        }
        snap.phase
    }

    #[test]
    fn every_phase_moves_only_as_the_log_allows() {
        use super::ExecutionPhase::{self, EndStalled, Ended, NeverRan, Running};

        for id in ["exec_1", "exec_2", "exec_9"] {
            assert!(exec(id).is_some(), "{id} is a valid execution id");
        }
        let ended_before = Ended {
            cause: EndCause::Exited,
            exit_code: Some(3),
        };
        let reach = |phase: ExecutionPhase| match phase {
            NeverRan => vec![],
            Running => vec![start("exec_1")],
            EndStalled(_) => vec![start("exec_1"), stall(exec("exec_1"), EndCause::Stopped)],
            Ended { .. } => vec![
                start("exec_1"),
                end(exec("exec_1"), EndCause::Exited, Some(3)),
            ],
        };
        let stalled_before = EndStalled(EndCause::Stopped);
        let starts = [NeverRan, Running, stalled_before, ended_before];
        for (name, starting) in starts.into_iter().enumerate() {
            assert_eq!(phase_after(reach(starting)), starting, "reaching {name}");
        }
        let lost = EndStalled(EndCause::Lost);
        let clean = Ended {
            cause: EndCause::Stopped,
            exit_code: Some(0),
        };
        let table = [
            ("start of a new execution", start("exec_2"), [Running; 4]),
            (
                "stall of the current execution",
                stall(exec("exec_1"), EndCause::Lost),
                [NeverRan, lost, lost, ended_before],
            ),
            (
                "stall with no execution",
                stall(None, EndCause::Lost),
                [NeverRan, lost, lost, ended_before],
            ),
            (
                "stall of another execution",
                stall(exec("exec_9"), EndCause::Lost),
                [NeverRan, Running, stalled_before, ended_before],
            ),
            (
                "end of the current execution",
                end(exec("exec_1"), EndCause::Stopped, Some(0)),
                [clean; 4],
            ),
            (
                "end with no execution",
                end(None, EndCause::Stopped, Some(0)),
                [clean; 4],
            ),
            (
                "end of another execution",
                end(exec("exec_9"), EndCause::Stopped, Some(0)),
                [clean, Running, stalled_before, ended_before],
            ),
        ];
        for (what, step, after) in table {
            for (starting, expected) in starts.into_iter().zip(after) {
                let mut events = reach(starting);
                events.push(step.clone());
                assert_eq!(phase_after(events), expected, "{what} from {starting:?}");
            }
        }
    }

    #[test]
    fn a_stalled_execution_is_still_live() {
        let mut snap = Snapshot::default();
        let ex = exec("exec_1");
        apply_rec(&mut snap, 1, ex.clone(), Source::Bridge, started().1);
        apply_rec(
            &mut snap,
            2,
            ex.clone(),
            Source::Bridge,
            EventKind::ExecutionEndStalled {
                cause: EndCause::Stopped,
                exit_code: Some(0),
                failures: 3,
                error: "checkpoint failed".into(),
            },
        );
        apply_rec(
            &mut snap,
            3,
            ex,
            Source::Claude,
            EventKind::JobStarted {
                job_id: "job_1".into(),
                kind: BackgroundJobKind::Bash,
            },
        );
        let input = snap_input(&snap, 10_000);
        assert_eq!(
            input.phase,
            super::ExecutionPhase::EndStalled(EndCause::Stopped)
        );
        assert_eq!(input.open_jobs, 1);
    }

    #[test]
    fn agent_queue_and_observed_events_leave_snapshot_and_quiet_ms_unchanged() {
        let mut snap = Snapshot::default();
        let ex = exec("exec_1");
        apply_rec(&mut snap, 1, ex.clone(), Source::Bridge, started().1);
        apply_rec(&mut snap, 2, ex.clone(), Source::Claude, tool("t1").1);
        let before = snap_input(&snap, 10_000);
        apply_rec(
            &mut snap,
            3,
            ex.clone(),
            Source::Gateway,
            EventKind::AgentQueueUpdated {
                terminal_address: "t1".into(),
                managed_session_id: Some("session_w".into()),
                queue_id: 11,
                action: "reordered".into(),
                mode: "queue".into(),
                status: "queued".into(),
                principal: "human".into(),
                summary: Some("reorder".into()),
                error: None,
            },
        );
        apply_rec(
            &mut snap,
            4,
            ex,
            Source::Observer,
            EventKind::AgentObserved {
                terminal_address: "t1".into(),
                managed_session_id: Some("session_w".into()),
                engine: Some("claude".into()),
                native_session_id: None,
                fidelity: "screen_only".into(),
                origins: vec!["herdr_pty".into()],
                event_kind: "screen_changed".into(),
                summary: Some("redraw".into()),
                observed_at_ms: Some(4_000),
                metadata: serde_json::json!({}),
            },
        );
        let after = snap_input(&snap, 10_000);
        assert_eq!(after, before);
        assert_eq!(after.evidence_seq, SessionSeq(2));
        assert_eq!(after.quiet_ms, Some(8_000));
        assert_eq!(after.progress_ms, Some(8_000));
    }
}
