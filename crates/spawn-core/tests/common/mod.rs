//! Shared MemoryStore / Bridge harness helpers for spawn-core integration tests.

use std::sync::Arc;
use std::time::Duration;

use spawn_core::bridge::{Bridge, TickReport};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::{ENGINE, GlobalPosition, ModelProfile, NewEvent};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{CommandQueue, EventLog, StoreError};
use spawn_core::time::{ManualClock, Timestamp};

pub const READY: &str = "❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";

pub fn term(cmd: u64) -> TerminalName {
    TerminalName::for_execution(&ExecutionId::for_command(CommandId(cmd)))
}

pub fn store_with_clock_at(ts: i64, ready: u64) -> (Arc<MemoryStore>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(Timestamp(ts)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    for cmd in 1..=ready {
        store.set_pane(&term(cmd), READY);
    }
    (store, clock)
}

pub fn submit_for(
    store: &MemoryStore,
    principal: &str,
    agent: &str,
    session: &str,
    key: &str,
    action: CommandAction,
) -> CommandId {
    store
        .submit(
            &Principal::new(principal).expect("valid principal"),
            &Submission {
                agent_id: AgentId::new(agent).expect("valid agent"),
                session_id: SessionId::new(session).expect("valid session"),
                idempotency_key: IdempotencyKey::new(key).expect("valid key"),
                action,
            },
        )
        .expect("submit succeeds")
}

pub fn start_action(
    prompt: &str,
    from: Option<&str>,
    model: Option<ModelProfile>,
) -> CommandAction {
    CommandAction::Start {
        engine: ENGINE.to_string(),
        prompt: prompt.to_string(),
        parent_session_id: None,
        from: from.map(str::to_string),
        model,
        charter: None,
        model_label: None,
    }
}

pub fn drive_ticks(
    bridge: &mut Bridge,
    store: &MemoryStore,
    mut stop: impl FnMut(&TickReport, &MemoryStore) -> bool,
) -> Result<TickReport, StoreError> {
    let mut total = TickReport::default();
    for attempt in 0..1_024 {
        let mut report = bridge.tick()?;
        total.commands += report.commands;
        total.warnings.append(&mut report.warnings);
        total.notes.append(&mut report.notes);
        if stop(&report, store) {
            return Ok(total);
        }
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    panic!("the commands did not finish in 1,024 claims")
}

pub fn events(store: &MemoryStore) -> Vec<NewEvent> {
    store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read succeeds")
        .into_iter()
        .map(|record| record.event)
        .collect()
}
