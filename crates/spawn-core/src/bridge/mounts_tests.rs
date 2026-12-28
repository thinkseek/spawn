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
