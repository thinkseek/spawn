//! What the model judge needs beyond the log: the terminal tail, the task,
//! and the model's latest reply.
//!
//! The task is read from storage. The terminal tail is a compute peek at
//! the terminal host; the Observer stores the copy it used as evidence, so the judgement
//! stays replayable from storage alone. The tail leaves the host through
//! here (the judge's evidence, the attention view's read back), so it is
//! masked here first: as it is only for a session whose newest start is
//! positively Claude Code's, through its engine's mask otherwise, a failed
//! lookup included (decision C2, N4; `spawn_core::driver::excerpt_for`).
//! The reply is read from the engine's transcript, from where the last read
//! ended.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use spawn_core::id::{SessionId, WorkspaceId};
use spawn_core::observe::reply::Reply;
use spawn_core::observe::{ObservationContext, Shown};
use spawn_core::port::{StoreError, TerminalHost};
use spawn_postgres::PostgresStore;

/// Lines of terminal captured for the judge.
const TAIL_LINES: usize = 60;

/// Reads of a transcript per call, at most: a long transcript is caught up
/// over several calls.
const READS_PER_CALL: usize = 8;

/// Context backed by PostgreSQL and the terminal host.
pub(crate) struct HostContext {
    store: Arc<PostgresStore>,
    terminals: Arc<dyn TerminalHost>,
    /// The reply followed in each transcript, by its path.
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

impl ObservationContext for HostContext {
    /// The session's latest from the store in one read
    /// ([`PostgresStore::session_latest`]): the tail is captured from its
    /// newest execution's terminal and masked by its newest start's engine,
    /// and the task is its latest. A read that failed is the error, so the
    /// Observer's tick fails and the loop reconnects; a tail the terminal
    /// host could not capture is only absent.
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
        session.as_str() == crate::supervise::SUPERVISOR_SESSION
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

    /// The context, with its store's session ended by the server right
    /// before its first read.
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
                    .expect("terminate")
                    .get(0);
                assert!(ended, "the context's session ends");
            }
            self.context.shown(session)
        }
    }

    /// A judge that records the task it is given: BLOCKED with one,
    /// WAITING without.
    #[derive(Default)]
    struct Judge(Mutex<Vec<Option<String>>>);

    impl StateJudge for Judge {
        fn name(&self) -> &'static str {
            "context-cut"
        }

        fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(input.task.clone());
            let state = if input.task.is_some() {
                SemanticState::Blocked
            } else {
                SemanticState::Waiting
            };
            Ok(Judgement::of(
                state,
                Confidence::new(0.9).expect("confidence"),
            ))
        }
    }

    /// Review R1 of PR #356 (P1): the server ends only the context's
    /// session inside an Observer tick, right before the context is read.
    /// The tick fails with the store's error: the judge is not asked
    /// without the session's task, and no judgement is written. Once the
    /// context's store has reconnected, the next tick judges with the task.
    /// The context reads through a store of its own here, so that only its
    /// read fails; the loop's runtime shares one store with it.
    #[test]
    fn a_context_cut_mid_tick_fails_the_tick_and_writes_no_judgement() {
        let schema = spawn_postgres::testing::TestSchema::new("context_cut");
        let context_store = Arc::new(schema.store());
        let mut admin = Client::connect(schema.url(), NoTls).expect("admin");
        // The context's session: the only one so far named after the schema.
        let pid: i32 = admin
            .query_one(
                "select pid from pg_stat_activity where application_name = $1",
                &[&schema.name()],
            )
            .expect("the context's session")
            .get(0);
        let store = Arc::new(schema.store());
        let agent = AgentId::new("agent_context_cut").expect("agent");
        let session = SessionId::new("session_context_cut").expect("session");
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("the schema");
        let command: i64 = admin
            .query_one(
                "select out_id from spawn_submit('human', 'context_key', \
                 'agent_context_cut', 'session_context_cut', $1)",
                &[&serde_json::json!({"type": "start", "prompt": "the task"})],
            )
            .expect("submit")
            .get(0);
        let command = CommandId(u64::try_from(command).expect("an id"));
        let execution = ExecutionId::for_command(command);
        let append = |source, kind| {
            store
                .append(NewEvent {
                    agent_id: agent.clone(),
                    session_id: session.clone(),
                    execution_id: Some(execution.clone()),
                    source,
                    source_event_id: None,
                    kind,
                })
                .expect("append");
        };
        append(
            Source::Bridge,
            EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/workspaces/1").expect("workspace"),
                command_id: command,
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        );
        append(
            Source::Claude,
            EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        );
        let terminals = Arc::new(MemoryStore::new("context-cut", Arc::new(SystemClock)));
        let context = HostContext::new(context_store.clone(), terminals);
        let before = context.shown(&session).expect("the context reads");
        assert_eq!(before.task.as_deref(), Some("the task"));
        let judge = Arc::new(Judge::default());
        let mut observer = Observer::new(store.clone())
            .with_context(Arc::new(CutOnContextRead {
                context,
                terminate: Mutex::new(Some((admin, pid))),
            }))
            .with_judge(judge.clone());

        let cut = observer.tick().expect_err("the context's read failed");
        assert!(matches!(cut, StoreError::Unreachable(_)), "{cut}");
        let judged = |judge: &Judge| {
            judge
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        assert!(judged(&judge).is_empty(), "the judge was not asked");
        let written = |store: &spawn_postgres::PostgresStore| {
            store
                .read_global(GlobalPosition(0), 20)
                .expect("the log")
                .into_iter()
                .filter(|record| {
                    matches!(&record.event.kind, EventKind::ObservationRecorded { .. })
                })
                .count()
        };
        assert_eq!(written(&store), 0, "no judgement was written");

        context_store
            .reconnect()
            .expect("the context's store reconnects");
        assert_eq!(observer.tick().expect("the tick"), 1);
        assert_eq!(judged(&judge), vec![Some("the task".to_string())]);
        assert_eq!(written(&store), 1);
    }
}
