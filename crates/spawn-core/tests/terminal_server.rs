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
fn terminal_server_recording_and_warning_matrix() {
    // 1. Records server immediately after execution.started
    let st = store();
    st.set_terminal_server(ServerSeen::Answers(Some(SERVER)));
    start(&st);
    let report = tick(st.clone(), &st);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(servers(&st), vec![("exec_1".to_string(), SERVER)]);
    let names: Vec<&str> = events(&st)
        .iter()
        .map(|e| e.kind.name())
        .filter(|n| n.starts_with("execution."))
        .collect();
    assert_eq!(names, ["execution.started", "execution.terminal_started"]);

    // 2. Host that cannot tell its server records nothing and warns nothing
    let st = store();
    start(&st);
    let report = tick(st.clone(), &st);
    assert!(started(&st) && servers(&st).is_empty() && report.warnings.is_empty());

    // 3. Failed append warns once naming the execution and clears on retry
    let st = store();
    st.set_terminal_server(ServerSeen::Answers(Some(SERVER)));
    start(&st);
    let log = Arc::new(Refusing(st.clone(), AtomicBool::new(true)));
    let report = tick(log.clone(), &st);
    assert!(started(&st) && servers(&st).is_empty());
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
        !tick(log, &st)
            .warnings
            .iter()
            .any(|w| w.contains("terminal server"))
    );

    // 4. Server gone right after start is warned naming the execution
    let st = store();
    st.set_terminal_server(ServerSeen::Gone);
    start(&st);
    let report = tick(st.clone(), &st);
    assert!(servers(&st).is_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("exec_1") && w.contains("terminal server")),
        "{:?}",
        report.warnings
    );
}
