use std::collections::{BTreeMap, HashSet};

use super::*;
use crate::event::{EventKind, JobEnd, NewEvent, Source};
use crate::id::AgentId;

fn active_with_follow_state() -> Active {
    let mut cursor = LineCursor {
        lines: 7,
        native: "native-1".to_string(),
        pending_tools: vec![(3, 1)],
        pending_cancels: BTreeMap::from([(
            (3, 1),
            PendingCancel::Task {
                job_id: "job-1".to_string(),
                how: JobEnd::Killed,
            },
        )]),
        open_jobs: BTreeSet::from(["job-1".to_string()]),
        open_subagents: BTreeSet::from(["sub-1".to_string()]),
        closed_jobs: BTreeSet::from(["done-1".to_string()]),
        last_step: Some(3),
    };
    cursor.pending_tools.push((4, 2));
    let follow = Follow {
        offset: 42,
        tail: b"tail-newline\ntrailing".to_vec(),
        cursor,
        ..Follow::default()
    };
    Active {
        execution_id: ExecutionId::new("exec_1").expect("exec"),
        workspace: WorkspaceId::new("1:/workspaces/1").expect("workspace"),
        driver: driver_or_default("agy"),
        checkpoint: None,
        reported_end: None,
        unmounting: false,
        follow,
        started_at: 123,
        preexisting_natives: HashSet::from(["pre-existing".to_string()]),
    }
}

fn view_with_active() -> SessionView {
    let event = NewEvent {
        agent_id: AgentId::new("agent_1").expect("agent"),
        session_id: SessionId::new("session_1").expect("session"),
        execution_id: None,
        source: Source::Bridge,
        source_event_id: None,
        kind: EventKind::MessageReceived {},
    };
    let mut view = SessionView::from_event(&event);
    view.engine = "agy".to_string();
    view.active = Some(active_with_follow_state());
    view
}

#[test]
fn fold_snapshot_preserves_follow_tail_cursor_and_preexisting_natives() {
    let view = view_with_active();
    let state = SessionFoldState::from_view(&view);
    let payload = encode_envelope(&state, "session_1", 9);
    let decoded = decode_envelope(&payload, "session_1").expect("decode envelope");
    assert_eq!(decoded.last_event_id, 9);
    let restored = decoded.state.into_view().expect("restore view");
    let active = restored.active.expect("active");
    let expected = active_with_follow_state();
    assert_eq!(active.follow.tail, expected.follow.tail);
    assert_eq!(active.follow.cursor, expected.follow.cursor);
    assert_eq!(active.preexisting_natives, expected.preexisting_natives);
}

#[test]
fn older_fold_snapshots_default_missing_follow_fields() {
    let state = SessionFoldState::from_view(&view_with_active());
    let mut value = serde_json::to_value(&state).expect("serialize state");
    let active = value["active"].as_object_mut().expect("active object");
    active.remove("tail");
    active.remove("cursor");
    active.remove("preexisting_natives");
    let legacy: SessionFoldState =
        serde_json::from_value(value).expect("deserialize legacy snapshot");
    let restored = legacy.into_view().expect("restore legacy view");
    let active = restored.active.expect("active");
    assert!(active.follow.tail.is_empty());
    assert_eq!(active.follow.cursor, LineCursor::default());
    assert!(active.preexisting_natives.is_empty());
}
