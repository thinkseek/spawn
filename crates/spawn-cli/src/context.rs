//! Observation context backed by PostgreSQL and the terminal host (`HostContext`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use spawn_core::id::{SessionId, WorkspaceId};
use spawn_core::observe::reply::Reply;
use spawn_core::observe::{ObservationContext, Shown};
use spawn_core::port::{StoreError, TerminalHost};
use spawn_postgres::PostgresStore;

const TAIL_LINES: usize = 60;
const READS_PER_CALL: usize = 8;

pub(crate) struct HostContext {
    store: Arc<PostgresStore>,
    terminals: Arc<dyn TerminalHost>,
    replies: Mutex<HashMap<String, Reply>>,
}

impl HostContext {
    pub(crate) fn new(store: Arc<PostgresStore>, terminals: Arc<dyn TerminalHost>) -> Self {
        Self {
            store,
            terminals,
            replies: Mutex::new(HashMap::new()),
        }
    }
}

pub(crate) fn is_perpetual_session(session: &str) -> bool {
    session == crate::supervise::SUPERVISOR_SESSION
        || session.starts_with("session_resident_")
        || session.starts_with("session_guardian_")
}

impl ObservationContext for HostContext {
    fn shown(&self, session: &SessionId) -> Result<Shown, StoreError> {
        let latest = self.store.session_latest(session)?;
        let screen_tail = latest.terminal.and_then(|(terminal, workspace)| {
            let workspace = WorkspaceId::new(workspace).ok()?;
            let text = self
                .terminals
                .capture_tail(&terminal, &workspace, TAIL_LINES)
                .ok()?;
            let text = spawn_core::driver::excerpt_for(latest.engine.as_deref(), &text);
            let trimmed = text.trim_end();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        });
        Ok(Shown {
            screen_tail,
            task: latest.task,
        })
    }

    fn reply(&self, workspace: &WorkspaceId, transcript: &str) -> Option<String> {
        let mut replies = self.replies.lock().unwrap_or_else(PoisonError::into_inner);
        let reply = replies.entry(transcript.to_string()).or_default();
        for _ in 0..READS_PER_CALL {
            let Ok(Some(bytes)) = self
                .terminals
                .read_from(workspace, transcript, reply.offset())
            else {
                break;
            };
            if bytes.is_empty() || !reply.feed(&bytes) {
                break;
            }
        }
        reply.text().map(str::to_string)
    }

    fn perpetual(&self, session: &SessionId) -> bool {
        is_perpetual_session(session.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::HostContext;
    use postgres::{Client, NoTls};
    use spawn_core::event::{ENGINE, EventKind, GlobalPosition, ModelProfile, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use spawn_core::memory::MemoryStore;
    use spawn_core::observation::{Confidence, SemanticState};
    use spawn_core::observe::{
        JudgeError, JudgeInput, Judgement, ObservationContext, Observer, Shown, StateJudge,
    };
    use spawn_core::port::{EventLog, StoreError};
    use spawn_core::time::SystemClock;
    use std::sync::{Arc, Mutex};

    struct CutOnContextRead {
        context: HostContext,
        terminate: Mutex<Option<(Client, i32)>>,
    }

    impl ObservationContext for CutOnContextRead {
        fn shown(&self, session: &SessionId) -> Result<Shown, StoreError> {
            if let Some((mut control, pid)) = self
                .terminate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let ended: bool = control
                    .query_one("select pg_terminate_backend($1, 2000)", &[&pid])
                    .unwrap()
                    .get(0);
                assert!(ended);
            }
            self.context.shown(session)
        }
    }

    #[derive(Default)]
    struct Judge(Mutex<Vec<Option<String>>>);

    impl StateJudge for Judge {
        fn name(&self) -> &'static str {
            "context-cut"
        }
        fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
            self.0.lock().unwrap().push(input.task.clone());
            let state = if input.task.is_some() {
                SemanticState::Blocked
            } else {
                SemanticState::Waiting
            };
            Ok(Judgement::of(state, Confidence::new(0.9).unwrap()))
        }
    }

    #[test]
    fn a_context_cut_mid_tick_fails_the_tick_and_writes_no_judgement() {
        let schema = spawn_postgres::testing::TestSchema::new("context_cut");
        let context_store = Arc::new(schema.store());
        let mut admin = Client::connect(schema.url(), NoTls).unwrap();
        let pid: i32 = admin
            .query_one(
                "select pid from pg_stat_activity where application_name = $1",
                &[&schema.name()],
            )
            .unwrap()
            .get(0);
        let store = Arc::new(schema.store());
        let (agent, session) = (
            AgentId::new("agent_context_cut").unwrap(),
            SessionId::new("session_context_cut").unwrap(),
        );
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let cid: i64 = admin
            .query_one(
                "select out_id from spawn_submit('human', 'context_key', 'agent_context_cut', 'session_context_cut', $1)",
                &[&serde_json::json!({"type": "start", "prompt": "the task"})],
            )
            .unwrap()
            .get(0);
        let command = CommandId(u64::try_from(cid).unwrap());
        let execution = ExecutionId::for_command(command);
        for (source, kind) in [
            (
                Source::Bridge,
                EventKind::ExecutionStarted {
                    engine: ENGINE.to_string(),
                    workspace: WorkspaceId::new("1:/workspaces/1").unwrap(),
                    command_id: command,
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            ),
            (
                Source::Claude,
                EventKind::TurnStopped {
                    input_tokens: None,
                    output_tokens: None,
                },
            ),
        ] {
            store
                .append(NewEvent {
                    agent_id: agent.clone(),
                    session_id: session.clone(),
                    execution_id: Some(execution.clone()),
                    source,
                    source_event_id: None,
                    kind,
                })
                .unwrap();
        }
        let context = HostContext::new(
            context_store.clone(),
            Arc::new(MemoryStore::new("context-cut", Arc::new(SystemClock))),
        );
        assert_eq!(
            context.shown(&session).unwrap().task.as_deref(),
            Some("the task")
        );
        let judge = Arc::new(Judge::default());
        let mut observer = Observer::new(store.clone())
            .with_context(Arc::new(CutOnContextRead {
                context,
                terminate: Mutex::new(Some((admin, pid))),
            }))
            .with_judge(judge.clone());

        assert!(matches!(
            observer.tick().unwrap_err(),
            StoreError::Unreachable(_)
        ));
        assert!(judge.0.lock().unwrap().is_empty());
        let written = || {
            store
                .read_global(GlobalPosition(0), 20)
                .unwrap()
                .into_iter()
                .filter(|r| matches!(&r.event.kind, EventKind::ObservationRecorded { .. }))
                .count()
        };
        assert_eq!(written(), 0);
        context_store.reconnect().unwrap();
        assert_eq!(observer.tick().unwrap(), 1);
        assert_eq!(*judge.0.lock().unwrap(), vec![Some("the task".to_string())]);
        assert_eq!(written(), 1);
    }

    #[test]
    fn perpetual_covers_supervisor_residents_and_guardians() {
        for s in [
            "session_supervisor",
            "session_resident_ops",
            "session_resident_acme_core",
            "session_guardian_desktop",
        ] {
            assert!(super::is_perpetual_session(s), "{s} should be perpetual");
        }
        assert!(!super::is_perpetual_session("session_worker_42"));
    }
}
