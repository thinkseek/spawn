//! Recording the terminal server an execution's terminal started on.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{drive_ticks, events, start_action, store_with_clock_at, submit_for};
use spawn_core::bridge::{Bridge, BridgeConfig, TickReport};
use spawn_core::event::{Appended, EventKind, EventRecord, GlobalPosition, NewEvent};
use spawn_core::id::SessionId;
use spawn_core::memory::MemoryStore;
use spawn_core::port::{EventLog, ServerSeen, StoreError, TerminalServer};

const SERVER: TerminalServer = TerminalServer {
    pid: 4242,
    started_at_ms: 1_794_330_336_000,
};

fn store() -> Arc<MemoryStore> {
    store_with_clock_at(1_000, 3).0
}

fn start(store: &MemoryStore) {
    submit_for(
        store,
        "tester",
        "agent_supervisor",
        "session_supervisor",
        "key_start",
        start_action("watch the fleet", None, None),
    );
}

fn tick(log: Arc<dyn EventLog>, store: &Arc<MemoryStore>) -> TickReport {
    let mut bridge = Bridge::new(
        log,
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    );
    bridge.recover().expect("recover succeeds");
    drive_ticks(&mut bridge, store, |r, _| r.commands == 0).expect("tick succeeds")
}

fn servers(store: &MemoryStore) -> Vec<(String, TerminalServer)> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::TerminalStarted { server } => Some((e.execution_id?.to_string(), server)),
            _ => None,
        })
        .collect()
}

fn started(store: &MemoryStore) -> bool {
    events(store)
        .iter()
        .any(|e| matches!(e.kind, EventKind::ExecutionStarted { .. }))
}

struct Refusing(Arc<MemoryStore>, AtomicBool);

impl EventLog for Refusing {
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError> {
        if self.1.load(Ordering::SeqCst) && matches!(event.kind, EventKind::TerminalStarted { .. })
        {
            return Err(StoreError::Backend("the write failed".to_string()));
        }
        self.0.append(event)
    }
    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        self.0.read_global(after, limit)
    }
    fn open_execution(&self, session: &SessionId) -> Result<Option<EventRecord>, StoreError> {
        self.0.open_execution(session)
    }
}

#[test]
fn a_started_terminal_records_the_server_it_runs_on_after_the_execution() {
    let store = store();
    store.set_terminal_server(ServerSeen::Answers(Some(SERVER)));
    start(&store);
    let report = tick(store.clone(), &store);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(servers(&store), vec![("exec_1".to_string(), SERVER)]);
    let names: Vec<&str> = events(&store)
        .iter()
        .map(|e| e.kind.name())
        .filter(|n| n.starts_with("execution."))
        .collect();
    assert_eq!(names, ["execution.started", "execution.terminal_started"]);
}

#[test]
fn a_host_that_cannot_tell_its_server_records_nothing_and_warns_nothing() {
    let store = store();
    start(&store);
    let report = tick(store.clone(), &store);
    assert!(started(&store) && servers(&store).is_empty() && report.warnings.is_empty());
}

#[test]
fn a_record_that_fails_is_warned_once_naming_the_execution() {
    let store = store();
    store.set_terminal_server(ServerSeen::Answers(Some(SERVER)));
    start(&store);
    let log = Arc::new(Refusing(store.clone(), AtomicBool::new(true)));
    let report = tick(log.clone(), &store);
    assert!(started(&store) && servers(&store).is_empty());
    let warned: Vec<_> = report
        .warnings
        .iter()
        .filter(|w| w.contains("terminal server"))
        .collect();
    assert_eq!(warned.len(), 1, "{:?}", report.warnings);
    assert!(
        warned[0].contains("exec_1") && warned[0].contains("the write failed"),
        "{warned:?}"
    );
    log.1.store(false, Ordering::SeqCst);
    assert!(
        !tick(log, &store)
            .warnings
            .iter()
            .any(|w| w.contains("terminal server"))
    );
}

#[test]
fn a_server_gone_right_after_the_start_is_warned_naming_the_execution() {
    let store = store();
    store.set_terminal_server(ServerSeen::Gone);
    start(&store);
    let report = tick(store.clone(), &store);
    assert!(servers(&store).is_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("exec_1") && w.contains("terminal server")),
        "{:?}",
        report.warnings
    );
}
