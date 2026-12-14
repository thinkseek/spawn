#![cfg(test)]
//! Drivers for the protected trust-guard contract: a resumable start
//! submission, outcome lookup, and clock-free work loop.

use std::sync::Arc;
use std::time::Duration;

use super::Bridge;
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{ENGINE, EventKind, GlobalPosition};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog};

pub(super) fn resumable_agent(number: u64) -> AgentId {
    AgentId::new(format!("agent_start_{number}")).expect("agent")
}

pub(super) fn resumable_session(number: u64) -> SessionId {
    SessionId::new(format!("session_start_{number}")).expect("session")
}

pub(super) fn submit_resumable_start(
    store: &Arc<MemoryStore>,
    number: u64,
    prompt: &str,
    pane: &str,
) -> CommandId {
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: resumable_agent(number),
                session_id: resumable_session(number),
                idempotency_key: IdempotencyKey::new(format!("start-{number}")).expect("key"),
                action: CommandAction::Start {
                    engine: ENGINE.to_string(),
                    prompt: prompt.to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit");
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        pane,
    );
    id
}

pub(super) fn command_outcome(store: &Arc<MemoryStore>, id: CommandId) -> Option<Outcome> {
    store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .find_map(|record| match record.event.kind {
            EventKind::CommandFinished {
                command_id,
                succeeded,
                error,
                ..
            } if command_id == id => Some(if succeeded {
                Outcome::Succeeded
            } else {
                Outcome::Failed(error.unwrap_or_default())
            }),
            _ => None,
        })
}

/// Drive released claims with no wall-clock sleep. The memory clock is
/// deliberately bypassed by this test-only queue helper.
pub(super) fn drive_work(
    bridge: &mut Bridge,
    store: &Arc<MemoryStore>,
    mut done: impl FnMut() -> bool,
) {
    drive_until(bridge, store, |_| done());
}

pub(super) fn drive_until(
    bridge: &mut Bridge,
    store: &Arc<MemoryStore>,
    mut done: impl FnMut(&Bridge) -> bool,
) {
    for attempt in 0..1_024 {
        if done(bridge) {
            return;
        }
        bridge.work().expect("work");
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(
        done(bridge),
        "the condition was not reached in 1,024 claims"
    );
}
