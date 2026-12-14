//! The Bridge's part in branching and merging.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{READY, drive_ticks, events, start_action, store_with_clock_at, submit_for, term};
use spawn_core::bridge::{
    Bridge, BridgeConfig, TickReport, claude_session_id, failure_key, transcript_path,
};
use spawn_core::command::CommandAction;
use spawn_core::event::{CheckpointReason, EndCause, EventKind, Fork, NewEvent, Source};
use spawn_core::id::{
    AgentId, BranchName, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{
    BaseMerge, Branch, Commit, EventLog, TerminalHost, WorkspaceError, WorkspaceStore,
};
use spawn_core::time::ManualClock;

const AT: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;
const LEFT_OUT: &str = "model.bin (200 MiB) is over the 100 MiB cap for one file in a checkpoint";

fn store_with_clock() -> (Arc<MemoryStore>, Arc<ManualClock>) {
    store_with_clock_at(1_000, 4)
}

fn store() -> Arc<MemoryStore> {
    store_with_clock().0
}

fn ws(n: u64) -> WorkspaceId {
    WorkspaceId::new(format!("{n}:/workspaces/{n}")).expect("valid workspace")
}

fn commit_rep(ch: &str) -> CommitId {
    CommitId::new(ch.repeat(40)).expect("valid commit")
}

fn bridge(store: &Arc<MemoryStore>) -> Bridge {
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_transcript_archive(store.clone())
}

fn started_with_clock() -> (Arc<MemoryStore>, Arc<ManualClock>, Bridge) {
    let (store, clock) = store_with_clock();
    let mut bridge = bridge(&store).with_clock(clock.clone());
    start(&store, None);
    quiet(&start_pass(&mut bridge, &store));
    (store, clock, bridge)
}

fn started_bridge() -> (Arc<MemoryStore>, Bridge) {
    let (store, _, bridge) = started_with_clock();
    (store, bridge)
}

fn tick(bridge: &mut Bridge) -> TickReport {
    bridge.tick().expect("tick")
}

fn tick_quiet(bridge: &mut Bridge) {
    quiet(&tick(bridge));
}

fn stop(store: &MemoryStore) {
    submit(store, "key_stop", CommandAction::Stop {});
}

fn turn(store: &MemoryStore, bridge: &mut Bridge, id: &str) {
    transcript(store, &[prompt(id), turn_end(id)]);
    tick_quiet(bridge);
}

fn checkpoint_reasons(store: &MemoryStore) -> Vec<CheckpointReason> {
    checkpoints(store).into_iter().map(|(r, _)| r).collect()
}

fn assert_ended_unmounted(store: &MemoryStore, cause: EndCause) {
    assert_eq!(ended(store), vec![cause]);
    assert_eq!(unmounts(store), 1);
}

fn unavail(msg: impl Into<String>) -> WorkspaceError {
    WorkspaceError::Unavailable(msg.into())
}

fn refused(code: &str, msg: impl Into<String>) -> WorkspaceError {
    WorkspaceError::Refused {
        code: code.to_string(),
        message: msg.into(),
    }
}

fn start_pass(bridge: &mut Bridge, store: &MemoryStore) -> TickReport {
    drive_ticks(bridge, store, |r, _| r.commands == 0).expect("resumable start")
}

fn submit(store: &MemoryStore, key: &str, action: CommandAction) {
    submit_for(store, "tester", "agent_one", "session_one", key, action);
}

fn start(store: &MemoryStore, from: Option<&str>) {
    submit(store, "key_start", start_action("work", from, None));
}

fn input(store: &MemoryStore, key: &str, text: &str) {
    submit(
        store,
        key,
        CommandAction::Input {
            text: text.to_string(),
            tags: Vec::new(),
        },
    );
}

fn fork(store: &MemoryStore) -> Option<Fork> {
    events(store)
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::ExecutionStarted { fork, .. } => Some(fork),
            _ => None,
        })
        .expect("an execution started")
}

fn checkpoints(store: &MemoryStore) -> Vec<(CheckpointReason, String)> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ArtifactCommitted {
                reason, artifact, ..
            } => Some((reason, artifact.commit.as_str().to_string())),
            _ => None,
        })
        .collect()
}

fn ended(store: &MemoryStore) -> Vec<EndCause> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ExecutionEnded { cause, .. } => Some(cause),
            _ => None,
        })
        .collect()
}

fn stalls(store: &MemoryStore) -> Vec<(EndCause, u32)> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ExecutionEndStalled {
                cause, failures, ..
            } => Some((cause, failures)),
            _ => None,
        })
        .collect()
}

fn ws_count(store: &MemoryStore, pred: impl Fn(&str) -> bool) -> usize {
    store.workspace_calls().iter().filter(|c| pred(c)).count()
}

fn unmounts(store: &MemoryStore) -> usize {
    ws_count(store, |c| c == "unmount")
}

fn commits(store: &MemoryStore) -> usize {
    ws_count(store, |c| c == "commit")
}

fn merges(store: &MemoryStore) -> usize {
    ws_count(store, |c| c.starts_with("merge"))
}

fn transcript_path_for(mount: u64, cmd: u64) -> String {
    transcript_path(
        &BridgeConfig::new("tester").claude_projects,
        &ws(mount),
        &claude_session_id(&ExecutionId::for_command(CommandId(cmd))),
    )
}

fn transcript_in(store: &MemoryStore, mount: u64, lines: &[String]) {
    store.append_file(&transcript_path_for(mount, 1), &(lines.join("\n") + "\n"));
}

fn transcript(store: &MemoryStore, lines: &[String]) {
    transcript_in(store, 1, lines);
}

fn tool_call(id: &str) -> Vec<String> {
    vec![
        format!(
            r#"{{"type":"assistant","uuid":"a-{id}",{AT},"message":{{"content":[{{"type":"tool_use","id":"{id}","name":"Bash"}}]}}}}"#
        ),
        format!(
            r#"{{"type":"user","uuid":"r-{id}",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}"}}]}}}}"#
        ),
    ]
}

fn turn_end(id: &str) -> String {
    format!(r#"{{"type":"system","subtype":"turn_duration","uuid":"t-{id}",{AT}}}"#)
}

fn prompt(id: &str) -> String {
    format!(r#"{{"type":"user","uuid":"p-{id}",{AT},"message":{{"content":"next"}}}}"#)
}

fn quiet(report: &TickReport) {
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

fn assert_warns(report: &TickReport, needle: &str) {
    assert!(
        report.warnings.iter().any(|w| w.contains(needle)),
        "{:?}",
        report.warnings
    );
}

fn pane(store: &MemoryStore, command: u64) -> String {
    store
        .capture_tail(
            &term(command),
            &WorkspaceId::new("1:/w").expect("valid"),
            200,
        )
        .expect("a pane")
}

fn reset_pane(store: &MemoryStore, command: u64) {
    store.set_pane(&term(command), READY);
}

fn typed_last(store: &MemoryStore) -> String {
    pane(store, 1)
        .rsplit("tok/s")
        .next()
        .unwrap_or_default()
        .to_string()
}

fn commit_failures(report: &TickReport) -> Vec<String> {
    report
        .warnings
        .iter()
        .filter(|w| w.starts_with("commit "))
        .cloned()
        .collect()
}

fn checkpoint_due(store: &MemoryStore, bridge: &mut Bridge, call: &str) {
    transcript(store, &tool_call(call));
    store.mark_dirty(&ws(1));
    tick_quiet(bridge);
}

#[test]
fn a_start_from_another_agent_forks_its_head_and_records_the_fork() {
    let store = store();
    let source = BranchName::new("agent_source").expect("valid branch");
    store.ensure_branch(&source, None).expect("source branch");
    start(&store, Some("agent_source"));
    let mut bridge = bridge(&store);
    quiet(&start_pass(&mut bridge, &store));
    assert_eq!(
        store.workspace_calls()[1..4],
        [
            "ensure_branch agent_one agent_source",
            "merge_main agent_one",
            "mount agent_one"
        ]
    );
    assert_eq!(
        fork(&store),
        Some(Fork {
            from: "agent_source".to_string(),
            commit: commit_rep("b"),
        })
    );
}

#[test]
fn an_existing_branch_ignores_from_with_a_warning() {
    let store = store();
    store
        .ensure_branch(&BranchName::new("agent_one").expect("valid branch"), None)
        .expect("own branch");
    start(&store, Some(&"b".repeat(40)));
    let mut bridge = bridge(&store);
    assert_warns(&start_pass(&mut bridge, &store), "ignored");
    assert_eq!(fork(&store), None, "no fork: the branch was there");
}

#[test]
fn a_from_that_names_no_commit_fails_the_start() {
    let store = store();
    start(&store, Some("-rf"));
    bridge(&store).tick().expect("tick");
    let names: Vec<&str> = events(&store).iter().map(|e| e.kind.name()).collect();
    assert_eq!(names, ["command.accepted", "command.finished"]);
}

#[test]
fn main_is_merged_cleanly_when_an_execution_starts_and_never_while_it_runs() {
    let (store, clock) = store_with_clock();
    let mut bridge = bridge(&store).with_clock(clock.clone());
    let merged = commit_rep("e");
    store.set_base_merge(BaseMerge::Merged {
        commit: merged.clone(),
        files: vec!["README.md".to_string()],
    });
    start(&store, None);
    store.fail_next_branch_record();
    assert!(bridge.tick().is_err(), "the log is down");
    assert!(checkpoints(&store).is_empty());

    clock.advance(Duration::from_mins(3));
    quiet(&start_pass(&mut bridge, &store));
    assert_eq!(
        checkpoints(&store),
        [(CheckpointReason::BaseMerged, merged.as_str().to_string())]
    );
    assert!(
        events(&store)
            .iter()
            .any(|e| matches!(e.kind, EventKind::ExecutionStarted { .. }))
    );
    let calls = store.workspace_calls();
    assert!(
        calls.iter().rposition(|c| c.starts_with("merge_main"))
            < calls.iter().rposition(|c| c.starts_with("mount")),
        "merged before the mount: {calls:?}"
    );

    let before = merges(&store);
    store.set_base_merge(BaseMerge::Merged {
        commit: commit_rep("f"),
        files: vec!["README.md".to_string()],
    });
    transcript(&store, &[prompt("1"), turn_end("1")]);
    for _ in 0..4 {
        clock.advance(Duration::from_mins(1));
        tick_quiet(&mut bridge);
    }
    assert_eq!(merges(&store), before, "no merge while it runs");
}

#[test]
fn a_conflict_at_a_start_leaves_the_branch_and_is_recorded_once() {
    let store = store();
    let mut bridge = bridge(&store);
    store.set_base_merge(BaseMerge::Conflicted {
        files: vec!["README.md".to_string()],
        marked: true,
    });
    start(&store, None);
    assert_warns(&start_pass(&mut bridge, &store), "README.md");
    let conflicts = |s: &MemoryStore| -> Vec<(Vec<String>, bool)> {
        events(s)
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::MergeConflicted { files, marked } => Some((files, marked)),
                _ => None,
            })
            .collect()
    };
    assert_eq!(conflicts(&store), [(vec!["README.md".to_string()], false)]);
    assert!(checkpoints(&store).is_empty());
    assert!(
        events(&store)
            .iter()
            .any(|e| matches!(e.kind, EventKind::ExecutionStarted { .. }))
    );

    stop(&store);
    tick_quiet(&mut bridge);
    submit(
        &store,
        "key_resume",
        CommandAction::Resume {
            prompt: None,
            model: None,
        },
    );
    start_pass(&mut bridge, &store);
    assert_eq!(conflicts(&store).len(), 1);
}

#[test]
fn a_failed_final_checkpoint_keeps_the_workspace_and_is_tried_again() {
    let (store, mut bridge) = started_bridge();
    store.fail_commits(true);
    stop(&store);
    tick(&mut bridge);
    assert_eq!(unmounts(&store), 0);
    assert!(ended(&store).is_empty());
    assert_warns(
        &start_pass(&mut bridge, &store),
        "final checkpoint failed (3 of 20)",
    );
    assert_eq!(unmounts(&store), 0);
    store.fail_commits(false);
    tick(&mut bridge);
    assert_ended_unmounted(&store, EndCause::Stopped);
}

fn stalled(store: &Arc<MemoryStore>, clock: &Arc<ManualClock>) -> Bridge {
    let mut bridge = bridge(store).with_clock(clock.clone());
    start(store, None);
    start_pass(&mut bridge, store);
    store.fail_commits(true);
    stop(store);
    tick(&mut bridge);
    assert_eq!(commits(store), 2);
    while commits(store) < 19 {
        tick(&mut bridge);
        assert!(stalls(store).is_empty());
    }
    let report = tick(&mut bridge);
    assert_eq!(commits(store), 20);
    assert!(
        report.warnings.iter().any(|w| {
            w.contains("FINAL CHECKPOINT FAILED 20 TIMES") && w.contains("STAYS MOUNTED")
        }),
        "{:?}",
        report.warnings
    );
    bridge
}

#[test]
fn a_final_checkpoint_that_keeps_failing_stalls_the_end_and_never_unmounts() {
    let (store, clock) = store_with_clock();
    let mut bridge = stalled(&store, &clock);
    assert_eq!(stalls(&store), vec![(EndCause::Stopped, 20)]);
    assert_eq!(unmounts(&store), 0);
    assert!(ended(&store).is_empty());
    assert!(
        !store
            .is_alive(&term(1), &WorkspaceId::new("1:/w").expect("valid"))
            .expect("alive?")
    );

    let wait = |secs: u64| clock.advance(Duration::from_secs(secs));
    wait(29);
    tick_quiet(&mut bridge);
    assert_eq!(commits(&store), 20);
    wait(1);
    let report = tick(&mut bridge);
    assert_eq!(commits(&store), 21);
    assert!(
        !report
            .warnings
            .iter()
            .any(|w| w.contains("FINAL CHECKPOINT FAILED"))
    );
    assert_eq!(unmounts(&store), 0);

    let mut bridge = self::bridge(&store).with_clock(clock.clone());
    bridge.recover().expect("recover");
    tick(&mut bridge);
    assert_eq!(commits(&store), 22);
    tick(&mut bridge);
    assert_eq!(commits(&store), 22);
    assert_eq!(stalls(&store).len(), 1);
    assert_eq!(unmounts(&store), 0);

    submit(&store, "key_stop_again", CommandAction::Stop {});
    tick(&mut bridge);
    assert_eq!(unmounts(&store), 0);

    store.fail_commits(false);
    wait(30);
    tick(&mut bridge);
    assert_ended_unmounted(&store, EndCause::Stopped);
}

#[test]
fn a_discard_unmounts_a_stalled_end() {
    let (store, clock) = store_with_clock();
    let mut bridge = stalled(&store, &clock);
    submit(&store, "key_discard", CommandAction::Discard {});
    assert_warns(&tick(&mut bridge), "discarded");
    assert_ended_unmounted(&store, EndCause::Stopped);
    let finished: Vec<bool> = events(&store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::CommandFinished { succeeded, .. } => Some(succeeded),
            _ => None,
        })
        .collect();
    assert_eq!(finished.last(), Some(&true));
}

fn resumed(ts: i64) -> (Arc<MemoryStore>, Arc<ManualClock>, Bridge) {
    let (store, clock) = store_with_clock_at(ts, 4);
    let mut bridge = bridge(&store).with_clock(clock.clone());
    start(&store, None);
    quiet(&start_pass(&mut bridge, &store));
    turn(&store, &mut bridge, "1");
    tick_quiet(&mut bridge);
    stop(&store);
    tick_quiet(&mut bridge);
    submit(
        &store,
        "key_resume",
        CommandAction::Resume {
            prompt: Some("go on".to_string()),
            model: None,
        },
    );
    let report = start_pass(&mut bridge, &store);
    assert!(
        report.warnings.iter().all(|w| w.contains("restored")),
        "{:?}",
        report.warnings
    );
    (store, clock, bridge)
}

#[test]
fn a_late_turn_end_of_an_earlier_execution_asks_no_checkpoint() {
    let (store, clock, mut bridge) = resumed(1_000);
    transcript_in(&store, 2, &tool_call("toolu_9")[..1]);
    tick_quiet(&mut bridge);

    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("valid agent"),
            session_id: SessionId::new("session_one").expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Claude,
            source_event_id: Some("t-late".to_string()),
            kind: EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        })
        .expect("append succeeds");
    let commits_before = commits(&store);
    for _ in 0..3 {
        clock.advance(Duration::from_mins(1));
        tick_quiet(&mut bridge);
    }
    assert_eq!(commits(&store), commits_before);

    transcript_in(&store, 2, &[tool_call("toolu_9")[1].clone(), turn_end("9")]);
    tick_quiet(&mut bridge);
    tick_quiet(&mut bridge);
    assert!(commits(&store) > commits_before);
}

#[test]
fn a_resumed_execution_reads_its_own_lines_by_position_whatever_time_they_claim() {
    let (store, _clock, mut bridge) = resumed(1_793_771_172_345);
    let path = transcript_path_for(2, 1);
    let length = store
        .read_from(&ws(2), &path, 0)
        .expect("read")
        .expect("restored")
        .len();
    let from = events(&store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ExecutionStarted {
                transcript_from, ..
            } => Some(transcript_from),
            _ => None,
        })
        .next_back()
        .expect("the resumed execution");
    assert_eq!(from, Some(u64::try_from(length).expect("small")));

    let line = |kind: &str, id: &str, at: &str| {
        let at = if at.is_empty() {
            String::new()
        } else {
            format!(r#""timestamp":"{at}","#)
        };
        match kind {
            "prompt" => {
                format!(r#"{{"type":"user","uuid":"p-{id}",{at}"message":{{"content":"next"}}}}"#)
            }
            _ => format!(
                r#"{{"type":"system","subtype":"turn_duration","uuid":"t-{id}",{at}"x":1}}"#
            ),
        }
    };
    transcript_in(
        &store,
        2,
        &[
            line("prompt", "2", "1970-01-01T00:00:00.000Z"),
            line("prompt", "3", "99999999999999999-11-04T05:46:12.000Z"),
            line("turn", "2", ""),
        ],
    );
    quiet(&bridge.tick().expect("read the turn"));
    let received: Vec<Option<String>> = events(&store)
        .into_iter()
        .filter(|e| e.execution_id == Some(ExecutionId::for_command(CommandId(3))))
        .filter(|e| matches!(e.kind, EventKind::MessageReceived {}))
        .map(|e| e.source_event_id)
        .collect();
    assert_eq!(received, [Some("p-2".to_string()), Some("p-3".to_string())]);
    let commits_before = commits(&store);
    quiet(&bridge.tick().expect("checkpoint"));
    assert!(commits(&store) > commits_before);
}

fn checkpoint_unrecorded(store: &MemoryStore, bridge: &mut Bridge) {
    start(store, None);
    quiet(&start_pass(bridge, store));
    transcript(store, &tool_call("toolu_1"));
    quiet(&bridge.tick().expect("read the tool call"));
    store.mark_dirty(&ws(1));
    store.fail_next_branch_record();
    assert!(bridge.tick().is_err(), "the log is down");
    assert!(checkpoints(store).is_empty());
}

#[test]
fn a_stop_records_a_waiting_checkpoint_before_the_end() {
    let store = store();
    let mut bridge = bridge(&store);
    checkpoint_unrecorded(&store, &mut bridge);
    stop(&store);
    tick_quiet(&mut bridge);
    let kinds: Vec<&str> = events(&store)
        .into_iter()
        .map(|e| e.kind.name())
        .filter(|n| matches!(*n, "artifact.committed" | "execution.ended"))
        .collect();
    assert_eq!(kinds, ["artifact.committed", "execution.ended"]);
    tick_quiet(&mut bridge);
    assert_eq!(checkpoints(&store).len(), 1);
}

#[test]
fn a_checkpoint_whose_record_waited_is_recorded_after_a_restart() {
    let store = store();
    let mut bridge = bridge(&store);
    checkpoint_unrecorded(&store, &mut bridge);
    let head = format!("{:040x}", 1);
    drop(bridge);

    for _ in 0..2 {
        let mut restarted = self::bridge(&store);
        restarted.recover().expect("recover");
        tick_quiet(&mut restarted);
        assert_eq!(
            checkpoints(&store),
            [(CheckpointReason::TurnStopped, head.clone())]
        );
    }
}

#[test]
fn a_record_the_log_keeps_refusing_holds_up_only_its_session() {
    let (store, mut bridge) = started_bridge();
    let two = SessionId::new("session_two").expect("valid session");
    submit_for(
        &store,
        "tester",
        "agent_two",
        "session_two",
        "key_start_two",
        start_action("work", None, None),
    );
    start_pass(&mut bridge, &store);

    let one = SessionId::new("session_one").expect("valid session");
    store.refuse_branch_records_of(&one, true);
    transcript(&store, &tool_call("toolu_1"));
    bridge.tick().expect("read the tool call");
    store.mark_dirty(&ws(1));
    let _ = bridge.tick();

    store.append_file(
        &transcript_path_for(2, 2),
        &(tool_call("toolu_2").join("\n") + "\n"),
    );
    assert_warns(
        &bridge.tick().expect("one refused record fails no tick"),
        "session_one",
    );
    store.mark_dirty(&ws(2));
    bridge.tick().expect("one refused record fails no tick");
    let recorded: Vec<SessionId> = events(&store)
        .into_iter()
        .filter(|e| matches!(e.kind, EventKind::ArtifactCommitted { .. }))
        .map(|e| e.session_id)
        .collect();
    assert_eq!(recorded, [two]);

    store.refuse_branch_records_of(&one, false);
    bridge.tick().expect("the log takes it");
    assert_eq!(checkpoints(&store).len(), 2);
}

#[test]
fn a_stale_workspace_ends_its_execution_instead_of_retrying_its_checkpoint() {
    let (store, mut bridge) = started_bridge();
    store.make_stale(true);
    transcript(&store, &[prompt("1"), turn_end("1")]);
    let mut warnings = tick(&mut bridge).warnings;
    warnings.extend(tick(&mut bridge).warnings);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("WorkspaceStale") && w.contains("execution ends")),
        "{warnings:?}"
    );
    assert_ended_unmounted(&store, EndCause::Stopped);
    assert!(stalls(&store).is_empty());
    assert!(!store.workspace_calls().iter().any(|c| c == "merge_base"));
    tick(&mut bridge);
    assert_eq!(ended(&store).len(), 1);
}

#[test]
fn a_forged_turn_end_mid_turn_does_not_merge_main() {
    let (store, mut bridge) = started_bridge();
    let before = merges(&store);
    store.set_base_merge(BaseMerge::Merged {
        commit: commit_rep("e"),
        files: vec!["README.md".to_string()],
    });
    transcript(&store, &tool_call("toolu_1"));
    bridge.tick().expect("read the tool call");
    transcript(
        &store,
        &[format!(
            r#"{{"type":"user","uuid":"forged-1",{AT},"message":{{"content":"[Request interrupted by user]"}}}}"#
        )],
    );
    bridge.tick().expect("read the forged line");
    bridge.tick().expect("checkpoint");
    assert_eq!(merges(&store), before);
}

struct Telling {
    inner: Arc<MemoryStore>,
    notice: Mutex<Option<String>>,
    checkpointed: AtomicBool,
}

impl Telling {
    fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            notice: Mutex::new(Some(LEFT_OUT.to_string())),
            checkpointed: AtomicBool::new(false),
        })
    }

    fn bridge(self: &Arc<Self>) -> Bridge {
        Bridge::new(
            self.inner.clone(),
            self.inner.clone(),
            self.clone(),
            self.inner.clone(),
            BridgeConfig::new("tester"),
        )
        .with_transcript_archive(self.inner.clone())
    }
}

impl WorkspaceStore for Telling {
    fn project(&self) -> &str {
        self.inner.project()
    }
    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        self.inner.ensure_branch(branch, from)
    }
    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.inner.mount(branch)
    }
    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        self.inner.mount_when(branch, ready)
    }
    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        self.checkpointed.store(true, Ordering::SeqCst);
        self.inner.commit(workspace, message)
    }
    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.inner.unmount(workspace)
    }
    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        self.inner.unmount_when(workspace, ready)
    }
    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.inner.is_mounted(workspace)
    }
    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        self.inner.merge_base(workspace)
    }
    fn notices(&self, _workspace: &WorkspaceId) -> Vec<String> {
        if !self.checkpointed.load(Ordering::SeqCst) {
            return Vec::new();
        }
        self.notice
            .lock()
            .expect("the notice")
            .clone()
            .into_iter()
            .collect()
    }
    fn notices_told(&self, _workspace: &WorkspaceId, notices: &[String]) {
        let mut notice = self.notice.lock().expect("the notice");
        if notice.as_ref().is_some_and(|text| notices.contains(text)) {
            *notice = None;
        }
    }
}

#[test]
fn a_notice_of_the_workspace_store_is_logged_and_told_with_the_next_prompt_once() {
    let store = store();
    let telling = Telling::new(store.clone());
    let mut bridge = telling.bridge();
    start(&store, None);
    start_pass(&mut bridge, &store);
    transcript(&store, &[prompt("1"), turn_end("1")]);
    let mut warnings = Vec::new();
    for _ in 0..2 {
        warnings.extend(bridge.tick().expect("checkpoint").warnings);
    }
    assert!(
        warnings.iter().any(|w| w.contains(LEFT_OUT)),
        "{warnings:?}"
    );
    assert!(
        !pane(&store, 1).contains(LEFT_OUT),
        "never typed unprompted"
    );

    reset_pane(&store, 1);
    input(&store, "key_input_1", "next");
    bridge.tick().expect("type");
    let typed = typed_last(&store);
    let told = typed.find(LEFT_OUT).expect("the notice was typed");
    assert!(typed[told..].contains("\n\nnext"), "{typed}");

    transcript(&store, &[prompt("2"), turn_end("2")]);
    bridge.tick().expect("read the turn");
    bridge.tick().expect("checkpoint");
    reset_pane(&store, 1);
    input(&store, "key_input_2", "again");
    bridge.tick().expect("type");
    let typed = typed_last(&store);
    assert!(
        typed.contains("again") && !typed.contains(LEFT_OUT),
        "{typed}"
    );
}

#[test]
fn a_notice_not_typed_yet_survives_a_restart_of_the_bridge() {
    let store = store();
    let telling = Telling::new(store.clone());
    let mut bridge = telling.bridge();
    start(&store, None);
    start_pass(&mut bridge, &store);
    transcript(&store, &[prompt("1"), turn_end("1")]);
    for _ in 0..2 {
        bridge.tick().expect("checkpoint");
    }
    drop(bridge);
    let mut restarted = telling.bridge();
    restarted.recover().expect("recover");
    reset_pane(&store, 1);
    input(&store, "key_input_1", "next");
    restarted.tick().expect("type");
    assert!(
        typed_last(&store).contains(LEFT_OUT),
        "{}",
        typed_last(&store)
    );
}

#[test]
fn a_checkpoint_whose_commit_failed_stays_due_and_is_committed_next_tick() {
    let (store, mut bridge) = started_bridge();
    turn(&store, &mut bridge, "1");
    store.mark_dirty(&ws(1));
    store.fail_commits(true);
    assert_warns(&tick(&mut bridge), "commit unavailable");
    assert!(checkpoints(&store).is_empty());
    store.fail_commits(false);
    tick_quiet(&mut bridge);
    assert_eq!(checkpoint_reasons(&store), [CheckpointReason::TurnStopped]);
}

#[test]
fn a_start_whose_prompt_may_have_been_typed_is_not_discarded() {
    let store = store();
    let mut bridge = bridge(&store);
    store.fail_next_submit();
    store.fail_commits(true);
    start(&store, None);
    start_pass(&mut bridge, &store);
    assert_eq!(unmounts(&store), 0);
    assert!(ended(&store).is_empty());
    tick(&mut bridge);
    assert_eq!(unmounts(&store), 0);
    store.fail_commits(false);
    tick(&mut bridge);
    assert_ended_unmounted(&store, EndCause::Lost);
}

#[test]
fn a_start_that_typed_nothing_is_discarded() {
    let store = store();
    let mut bridge = bridge(&store);
    store.set_pane(&term(1), "loading…");
    store.fail_commits(true);
    start(&store, None);
    start_pass(&mut bridge, &store);
    assert_ended_unmounted(&store, EndCause::Lost);
}

fn turn_and_checkpoints(store: &MemoryStore) -> Vec<&'static str> {
    events(store)
        .into_iter()
        .map(|e| e.kind.name())
        .filter(|n| {
            matches!(
                *n,
                "artifact.committed" | "turn.stopped" | "turn.failed" | "message.received"
            )
        })
        .collect()
}

#[test]
fn a_turn_end_is_recorded_after_its_checkpoint() {
    let (store, mut bridge) = started_bridge();
    transcript(&store, &[prompt("1")]);
    tick_quiet(&mut bridge);
    store.mark_dirty(&ws(1));
    transcript(&store, &[turn_end("1")]);
    tick_quiet(&mut bridge);
    assert_eq!(
        turn_and_checkpoints(&store),
        ["message.received", "artifact.committed", "turn.stopped"]
    );
    assert_eq!(checkpoint_reasons(&store), [CheckpointReason::TurnStopped]);
    tick_quiet(&mut bridge);
    assert_eq!(checkpoints(&store).len(), 1);
}

#[test]
fn an_unchanged_turn_is_checkpointed_before_its_end_is_recorded() {
    let (store, mut bridge) = started_bridge();
    let before = commits(&store);
    turn(&store, &mut bridge, "1");
    assert_eq!(
        turn_and_checkpoints(&store),
        ["message.received", "turn.stopped"]
    );
    assert!(commits(&store) > before);
}

#[test]
fn a_turn_end_waits_for_its_checkpoint_when_the_commit_fails() {
    let (store, mut bridge) = started_bridge();
    store.mark_dirty(&ws(1));
    store.fail_commits(true);
    transcript(&store, &[prompt("1"), turn_end("1")]);
    assert_warns(&tick(&mut bridge), "commit unavailable");
    assert_eq!(turn_and_checkpoints(&store), ["message.received"]);
    store.fail_commits(false);
    tick_quiet(&mut bridge);
    assert_eq!(
        turn_and_checkpoints(&store),
        ["message.received", "artifact.committed", "turn.stopped"]
    );
}

#[test]
fn the_bridge_types_only_while_it_holds_the_workspace() {
    let (store, clock, mut bridge) = started_with_clock();
    turn(&store, &mut bridge, "1");
    input(&store, "key_input", "more");
    for _ in 0..3 {
        tick_quiet(&mut bridge);
        clock.advance(Duration::from_secs(1));
    }
    assert_eq!(store.submitted_held(), vec![true, true]);
}

#[test]
fn what_an_engine_writes_as_it_dies_is_in_its_final_checkpoint() {
    let execution = ExecutionId::for_command(CommandId(1));
    let terminal = term(1);
    for (how, cause) in [
        ("stop", EndCause::Stopped),
        ("exit", EndCause::Exited),
        ("lost", EndCause::Lost),
    ] {
        let (store, mut bridge) = started_bridge();
        store.write_as_it_dies(&terminal);
        match how {
            "stop" => stop(&store),
            "exit" => store.append_file(&format!("{}/.spawn/exit-{execution}", ws(1).path()), "0"),
            _ => store.untrack(&terminal, "a shell restored at a prompt"),
        }
        tick(&mut bridge);
        assert_eq!(ended(&store), vec![cause], "{how}");
        assert_eq!(store.unmounted_dirty(), Vec::new(), "{how}");
        assert_eq!(checkpoints(&store).len(), 1, "{how}");
    }
}

#[test]
fn a_runner_that_outlives_its_kill_holds_its_workspace_until_it_is_gone() {
    let (store, clock, mut bridge) = started_with_clock();
    let terminal = term(1);
    store.write_as_it_dies(&terminal);
    store.outlive_kills(&terminal, 20);
    stop(&store);
    tick(&mut bridge);
    assert_eq!(store.terminates(), 1);
    for _ in 0..5 {
        tick(&mut bridge);
    }
    clock.advance(Duration::from_secs(29));
    tick(&mut bridge);
    assert_eq!(store.terminates(), 1);

    let wait = || clock.advance(Duration::from_secs(30));
    let mut warned = Vec::new();
    for ticks in 1..=60 {
        if !stalls(&store).is_empty() {
            break;
        }
        wait();
        warned.extend(tick(&mut bridge).warnings);
        assert!(ticks < 60, "never stalls in {ticks} ticks: {warned:?}");
    }
    assert_eq!(store.terminates(), 20);
    assert_eq!(stalls(&store), vec![(EndCause::Stopped, 20)]);
    assert!(
        warned
            .iter()
            .any(|w| w.contains("THE RUNNER OUTLIVED ITS KILL 20 TIMES")),
        "{warned:?}"
    );
    assert_eq!((commits(&store), unmounts(&store)), (0, 0));
    assert!(ended(&store).is_empty());

    submit(&store, "key_discard", CommandAction::Discard {});
    tick(&mut bridge);
    assert_eq!((store.terminates(), unmounts(&store)), (20, 0));

    wait();
    tick(&mut bridge);
    assert_ended_unmounted(&store, EndCause::Stopped);
    assert_eq!(store.unmounted_dirty(), Vec::new());
}

#[test]
fn a_failing_commit_is_reported_once_until_it_gets_through() {
    let (store, mut bridge) = started_bridge();
    let err = || unavail("git rev-parse refs/heads/agent_one: fatal: ambiguous argument");
    store.fail_commits_saying(Some(err()));
    checkpoint_due(&store, &mut bridge, "toolu_1");
    assert_eq!(
        commit_failures(&tick(&mut bridge)),
        ["commit unavailable: git rev-parse refs/heads/agent_one: fatal: ambiguous argument"]
    );
    let before = commits(&store);
    for _ in 0..5 {
        let report = tick(&mut bridge);
        quiet(&report);
        assert!(report.notes.is_empty(), "{:?}", report.notes);
    }
    assert_eq!(commits(&store), before + 5);
    assert!(checkpoints(&store).is_empty());

    store.fail_commits_saying(None);
    let report = tick(&mut bridge);
    quiet(&report);
    assert_eq!(report.notes, ["session_one: commit available again"]);
    assert_eq!(checkpoints(&store).len(), 1);
    assert!(tick(&mut bridge).notes.is_empty());

    store.fail_commits_saying(Some(err()));
    checkpoint_due(&store, &mut bridge, "toolu_2");
    assert_eq!(commit_failures(&tick(&mut bridge)).len(), 1);
}

#[test]
fn a_commit_failure_is_reported_once_per_cause() {
    let (store, mut bridge) = started_bridge();
    let add = |file: &str| {
        unavail(format!(
            "git add -A: error: insufficient permission for adding an object to repository \
             database /store/objects\nerror: {file}: failed to insert into database"
        ))
    };
    let locked = |commit: &str| {
        refused(
            "Locked",
            format!("update-ref refs/heads/agent_one {commit}: cannot lock ref"),
        )
    };
    let mut logged = Vec::new();
    store.fail_commits_saying(Some(add("five.txt")));
    checkpoint_due(&store, &mut bridge, "toolu_1");
    for step in [
        add("five.txt"),
        add("a5.txt"),
        add("five.txt"),
        locked(&"1".repeat(40)),
        locked(&"2".repeat(40)),
        locked(&format!("{:040x}", 0xabc_u64)),
    ] {
        store.fail_commits_saying(Some(step));
        logged.extend(commit_failures(&tick(&mut bridge)));
    }
    assert_eq!(logged.len(), 2, "one line per cause: {logged:?}");
    assert!(
        logged[0].starts_with("commit unavailable: git add -A"),
        "{logged:?}"
    );
    assert!(
        logged[1].starts_with("commit refused Locked: update-ref"),
        "{logged:?}"
    );
    store.fail_commits_saying(None);
    let report = tick(&mut bridge);
    assert!(commit_failures(&report).is_empty());
    assert_eq!(report.notes, ["session_one: commit available again"]);
}

#[test]
fn a_failure_key_masks_ids_and_reads_the_first_line() {
    let fresh = |commit: &str| {
        failure_key(&unavail(format!(
            "git update-ref refs/heads/a {commit} {}: fatal: cannot lock ref",
            "f".repeat(40)
        )))
    };
    assert_eq!(fresh(&"1".repeat(40)), fresh(&"2".repeat(40)));
    assert_eq!(
        fresh(&"a".repeat(40)),
        "unavailable: git update-ref refs/heads/a <id> <id>: fatal: cannot lock ref"
    );
    assert_eq!(
        failure_key(&unavail("one\ntwo")),
        failure_key(&unavail("one\nthree"))
    );
    assert_ne!(failure_key(&unavail("one")), failure_key(&unavail("two")));
    assert_eq!(
        failure_key(&unavail("added cafe 123456")),
        "unavailable: added cafe 123456"
    );
    assert_eq!(
        failure_key(&refused("NoCommit", "abcdef0 gone\nmore")),
        "refused NoCommit: <id> gone"
    );
    assert_ne!(
        failure_key(&refused("A", "x")),
        failure_key(&refused("B", "x"))
    );
}

#[test]
fn a_branch_made_again_by_a_checkpoint_is_recorded_before_the_checkpoint() {
    let (store, mut bridge) = started_bridge();
    let branch = BranchName::new("agent_one").expect("valid branch");
    store.lose_branch(&branch);
    transcript(&store, &tool_call("toolu_1"));
    quiet(&bridge.tick().expect("read the tool call"));
    store.fail_next_branch_record();
    bridge.tick().expect_err("the log is down");
    let recorded = |s: &MemoryStore| -> Vec<(&'static str, String, Option<String>)> {
        events(s)
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::ArtifactBranchRecreated { artifact, parent } => Some((
                    "artifact.branch_recreated",
                    artifact.commit.as_str().to_string(),
                    parent.map(|p| p.as_str().to_string()),
                )),
                EventKind::ArtifactCommitted { artifact, .. } => Some((
                    "artifact.committed",
                    artifact.commit.as_str().to_string(),
                    None,
                )),
                _ => None,
            })
            .collect()
    };
    assert!(recorded(&store).is_empty());
    let head = store
        .branch_head(&branch)
        .expect("head")
        .expect("made again")
        .as_str()
        .to_string();
    quiet(&bridge.tick().expect("the log is back"));
    let base = "b".repeat(40);
    assert_eq!(
        recorded(&store),
        [
            (
                "artifact.branch_recreated",
                head.clone(),
                Some(base.clone())
            ),
            ("artifact.committed", head, None),
        ]
    );

    store.lose_branch(&branch);
    transcript(&store, &tool_call("toolu_2"));
    quiet(&bridge.tick().expect("read the tool call"));
    let report = bridge.tick().expect("made again, recorded");
    let lines: Vec<_> = report
        .warnings
        .iter()
        .filter(|w| w.contains("was gone from its store"))
        .collect();
    assert_eq!(lines.len(), 1, "{:?}", report.warnings);
    assert!(
        lines[0]
            .starts_with("session_one: branch agent_one was gone from its store; made again at ")
            && lines[0].ends_with(&format!("from the workspace, on {base}")),
        "{}",
        lines[0]
    );
    assert_eq!(recorded(&store).len(), 4);

    checkpoint_due(&store, &mut bridge, "toolu_3");
    quiet(&bridge.tick().expect("an ordinary checkpoint"));
    let all = recorded(&store);
    assert_eq!(all.len(), 5);
    assert_eq!(all[4].0, "artifact.committed");
}
