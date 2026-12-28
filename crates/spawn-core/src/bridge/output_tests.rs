use std::collections::HashSet;
use std::sync::Arc;

use super::*;
use crate::bridge::config::BridgeConfig;
use crate::driver::driver_or_default;
use crate::event::EventKind;
use crate::id::{AgentId, BranchName, ExecutionId, SessionId};
use crate::memory::MemoryStore;
use crate::port::{EventLog, WorkspaceStore};
use crate::time::SystemClock;

#[test]
fn pending_line_len_counts_only_tail_since_last_newline() {
    assert_eq!(pending_line_len(b"", b"abc"), 3);
    assert_eq!(pending_line_len(b"old\nnew", b"rest"), 7);
    assert_eq!(pending_line_len(b"old\n", b"rest"), 4);
    assert_eq!(pending_line_len(b"no-newline", b""), 10);
}

fn retry_fixture() -> (
    Arc<MemoryStore>,
    Bridge,
    AgentId,
    SessionId,
    Active,
    Vec<u8>,
    usize,
) {
    let store = Arc::new(MemoryStore::new("test", Arc::new(SystemClock)));
    let branch = BranchName::new("main").expect("branch");
    store.ensure_branch(&branch, None).expect("branch");
    let workspace = store.mount(&branch).expect("mount");
    let bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    );
    let mut active = Active {
        execution_id: ExecutionId::new("exec_1").expect("exec"),
        workspace,
        driver: driver_or_default("gemini"),
        checkpoint: None,
        reported_end: None,
        unmounting: false,
        follow: super::super::follow::Follow::default(),
        started_at: 0,
        preexisting_natives: HashSet::new(),
    };
    active.follow.cursor.native = "native-1".to_string();
    let all = concat!(
        "{\"type\":\"tool_use\",\"tool_id\":\"t1\",\"tool_name\":\"run_command\",\"parameters\":{}}\n",
        "{\"type\":\"tool_result\",\"tool_id\":\"t1\",\"output\":\"ok\"}\n",
        "{\"type\":\"result\",\"stats\":{\"input_tokens\":1,\"output_tokens\":2}}\n",
    )
    .as_bytes()
    .to_vec();
    let last_start = all
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|at| {
            all[..at]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |i| i + 1)
        })
        .expect("lines");
    let agent_id = AgentId::new("agent_1").expect("agent");
    let session = SessionId::new("session_1").expect("session");
    (store, bridge, agent_id, session, active, all, last_start)
}

#[test]
fn checkpoint_retry_restores_cursor_before_failed_turn_line() {
    let (store, bridge, agent_id, session, mut active, all, last_start) = retry_fixture();
    let path = "gemini/transcript.jsonl";
    let target = TranscriptTarget {
        agent_id: &agent_id,
        session: &session,
        native: "native-1",
        path,
    };
    let mut newly_seen = Vec::new();
    let mut prefetch = FollowPrefetch {
        read: None,
        parsed: None,
        precommitted: None,
        newly_seen: &mut newly_seen,
    };
    let mut report = TickReport::default();
    store.fail_commits(true);
    let ok = bridge
        .ingest_followed_bytes(
            &target,
            &mut active,
            &all[..all.len() - 1],
            &mut prefetch,
            &mut report,
        )
        .expect("first ingest");
    assert!(!ok, "checkpoint failure must stop the pass");
    assert_eq!(active.follow.offset, last_start as u64);
    assert_eq!(active.follow.cursor.lines, 2);
    assert_eq!(active.follow.cursor.native, "native-1");

    store.fail_commits(false);
    let ok = bridge
        .ingest_followed_bytes(
            &target,
            &mut active,
            &all[last_start..all.len() - 1],
            &mut prefetch,
            &mut report,
        )
        .expect("retry ingest");
    assert!(ok, "retry should complete once commit succeeds");
    assert_eq!(active.follow.cursor.lines, 3);

    let events = store
        .read_global(crate::event::GlobalPosition(0), 100)
        .expect("events");
    let stopped = events
        .iter()
        .find(|record| matches!(record.event.kind, EventKind::TurnStopped { .. }))
        .expect("turn stopped event");
    assert!(
        stopped
            .event
            .source_event_id
            .as_deref()
            .is_some_and(|id| id.starts_with("gemini:3:")),
        "source_event_id shifted: {:?}",
        stopped.event.source_event_id
    );
    assert!(events.iter().any(|record| matches!(
        &record.event.kind,
        EventKind::ToolCompleted { tool_use_id, .. } if tool_use_id == "t1"
    )));
}

fn follow_replacement_keeps_line_cursor(engine: &str, lines: [&str; 2]) {
    let store = Arc::new(MemoryStore::new("test", Arc::new(SystemClock)));
    let branch = BranchName::new("main").expect("branch");
    store.ensure_branch(&branch, None).expect("branch");
    let workspace = store.mount(&branch).expect("mount");
    let bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    );
    let mut active = Active {
        execution_id: ExecutionId::new("exec_1").expect("exec"),
        workspace,
        driver: driver_or_default(engine),
        checkpoint: None,
        reported_end: None,
        unmounting: false,
        follow: super::super::follow::Follow::default(),
        started_at: 0,
        preexisting_natives: HashSet::new(),
    };
    active.follow.cursor.native = "native-1".to_string();
    let agent_id = AgentId::new("agent_1").expect("agent");
    let session = SessionId::new("session_1").expect("session");
    let path = bridge.transcript_of(
        active.driver,
        &active.workspace,
        Some(agent_id.as_str()),
        "native-1",
    );
    let follow = |active: &mut Active| {
        let mut newly_seen = Vec::new();
        let prefetch = FollowPrefetch {
            read: None,
            parsed: None,
            precommitted: None,
            newly_seen: &mut newly_seen,
        };
        let mut report = TickReport::default();
        bridge
            .follow_output(
                &agent_id,
                &session,
                Some("native-1"),
                active,
                prefetch,
                &mut report,
            )
            .expect("follow");
        report
    };
    let received = || {
        store
            .read_global(crate::event::GlobalPosition(0), 100)
            .expect("events")
            .iter()
            .filter(|record| matches!(record.event.kind, EventKind::MessageReceived {}))
            .count()
    };
    store.replace_file(&path, format!("{}\n{}\n", lines[0], lines[1]).as_bytes());
    let report = follow(&mut active);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(active.follow.cursor.lines, 2);
    assert_eq!(received(), 2);

    store.replace_file(&path, format!("{}\n", lines[0]).as_bytes());
    let report = follow(&mut active);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("reading it again from the start")),
        "{:?}",
        report.warnings
    );
    assert_eq!(active.follow.cursor.lines, 1);
    assert_eq!(active.follow.cursor.native, "native-1");
    assert_eq!(received(), 2, "re-read must keep {engine} line source ids");
}

#[test]
fn codex_transcript_replacement_resets_line_cursor() {
    follow_replacement_keeps_line_cursor(
        "codex",
        [
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"one"}}"#,
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"two"}}"#,
        ],
    );
}

#[test]
fn gemini_transcript_replacement_resets_line_cursor() {
    follow_replacement_keeps_line_cursor(
        "gemini",
        [
            r#"{"type":"user","content":"one"}"#,
            r#"{"type":"user","content":"two"}"#,
        ],
    );
}
