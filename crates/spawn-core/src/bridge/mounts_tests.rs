use super::*;
use crate::event::{CommandStep, EventKind};
use crate::id::{AgentId, SessionId, WorkspaceId};

fn event(kind: EventKind) -> NewEvent {
    NewEvent {
        agent_id: AgentId::new("agent_1").expect("agent"),
        session_id: SessionId::new("session_1").expect("session"),
        execution_id: None,
        source: Source::Bridge,
        source_event_id: None,
        kind,
    }
}

#[test]
fn fold_mount_liveness_removes_command_on_command_finished() {
    let mut mounted = HashMap::new();
    let mut open_executions = HashSet::new();
    let command = CommandId(7);
    fold_mount_liveness(
        &event(EventKind::CommandStepped {
            command_id: command,
            step: CommandStep::Mounted,
            workspace: Some(WorkspaceId::new("1:/w/1").expect("workspace")),
        }),
        &mut mounted,
        &mut open_executions,
    );
    assert!(mounted.contains_key(&command));
    fold_mount_liveness(
        &event(EventKind::CommandFinished {
            command_id: command,
            succeeded: true,
            error: None,
        }),
        &mut mounted,
        &mut open_executions,
    );
    assert!(mounted.is_empty());
}

#[test]
fn bridge_drop_detaches_hung_mount_worker_within_bounded_drain() {
    let store = Arc::new(crate::memory::MemoryStore::new(
        "test",
        Arc::new(crate::time::SystemClock),
    ));
    let mut config = crate::bridge::BridgeConfig::new("tester");
    config.mount_drain = Duration::from_millis(30);
    let mut bridge = crate::bridge::Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    );
    let (unblock, wait) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(
        move || -> Result<WorkspaceId, crate::port::WorkspaceError> {
            let _ = wait.recv();
            WorkspaceId::new("1:/workspaces/1")
                .map_err(|error| crate::port::WorkspaceError::Unavailable(error.to_string()))
        },
    );
    bridge.mounting.insert(
        CommandId(1),
        PendingMount {
            agent_id: AgentId::new("agent_1").expect("agent"),
            session_id: SessionId::new("session_1").expect("session"),
            branch: BranchName::new("main").expect("branch"),
            cancel: Arc::new(AtomicBool::new(false)),
            handle,
            cancelled: false,
        },
    );
    let started = std::time::Instant::now();
    drop(bridge);
    let elapsed = started.elapsed();
    unblock.send(()).expect("unblock worker");
    assert!(
        elapsed >= Duration::from_millis(20) && elapsed < Duration::from_millis(300),
        "drop waited {elapsed:?}"
    );
}

#[test]
fn bridge_drop_clamps_overflowing_drain_and_reaps_detached_mount() {
    let store = Arc::new(crate::memory::MemoryStore::new(
        "test",
        Arc::new(crate::time::SystemClock),
    ));
    let mut config = crate::bridge::BridgeConfig::new("tester");
    config.mount_drain = Duration::MAX;
    let mut bridge = crate::bridge::Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    );
    let (unblock, wait) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(
        move || -> Result<WorkspaceId, crate::port::WorkspaceError> {
            let _ = wait.recv();
            WorkspaceId::new("1:/workspaces/1")
                .map_err(|error| crate::port::WorkspaceError::Unavailable(error.to_string()))
        },
    );
    bridge.mounting.insert(
        CommandId(1),
        PendingMount {
            agent_id: AgentId::new("agent_1").expect("agent"),
            session_id: SessionId::new("session_1").expect("session"),
            branch: BranchName::new("main").expect("branch"),
            cancel: Arc::new(AtomicBool::new(false)),
            handle,
            cancelled: false,
        },
    );
    let started = std::time::Instant::now();
    drop(bridge);
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "drop waited {:?}",
        started.elapsed()
    );
    unblock.send(()).expect("unblock worker");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if store.workspace_calls().iter().any(|c| c == "unmount") {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "detached mount worker result was never cleaned up: {:?}",
        store.workspace_calls()
    );
}
