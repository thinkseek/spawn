//! Issue #11, through the Bridge: main's copies for a conflict markers
//! cannot show (`.spawn/main`, never committed) outlive the remount a resume
//! does. The engine is lost after the copies were made; the Bridge's resume
//! merges main only when it is clean (it is not) and mounts the branch
//! afresh, and the copies the persisted note names are there again. The
//! Bridge types into the engine while it holds the workspace's lock (issue
//! #7), which a real git workspace takes: the start's prompt and the
//! resume's are typed, so the hold and the store's own use of the lock do
//! not deadlock.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use spawn_core::bridge::{Bridge, BridgeConfig};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::{ENGINE, GlobalPosition, NewEvent};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{BaseMerge, CommandQueue, EventLog, WorkspaceStore};
use spawn_core::time::{ManualClock, Timestamp};
use spawn_host::{
    CasMerkleStore, D6RefKind, D6Workspace, InMemoryRefLedger, MAIN_COPIES, PublishRequest,
};

/// A ready pane: input box empty, status line below it.
const READY: &str = "❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";

fn stage_tree(cas: &CasMerkleStore, files: &[(&str, &[u8])]) -> spawn_cas::Digest {
    let entries: Vec<_> = files
        .iter()
        .map(|(name, bytes)| {
            let (digest, size) = cas.put_bytes_blob(bytes).expect("blob");
            spawn_cas::TreeEntry::file(name.as_bytes().to_vec(), &digest, size)
        })
        .collect();
    let tree = spawn_cas::Tree::from_entries(entries).expect("tree");
    cas.put_tree_cached(&tree).expect("put tree")
}

fn seed_main(
    cas: &CasMerkleStore,
    ledger: &InMemoryRefLedger,
    project: &str,
    files: &[(&str, &[u8])],
) -> spawn_cas::Digest {
    let tree = stage_tree(cas, files);
    let body = spawn_host::format_commit_body(
        "spawn-test <spawn@localhost> 1000 +0000",
        "spawn-test <spawn@localhost> 1000 +0000",
        "base\n",
    );
    cas.publish_snapshot(
        ledger,
        &PublishRequest {
            project,
            ref_name: "main",
            kind: D6RefKind::Main,
            expected_ref: None,
            tree: &tree,
            parents: &[],
            commit_body: &body,
            created_at_ms: 1_000_000,
            reason: "seed main",
            landing_task_id: None,
        },
    )
    .expect("publish main")
    .snapshot
}

fn advance_main_notes(
    cas: &CasMerkleStore,
    ledger: &InMemoryRefLedger,
    main_v1: &spawn_cas::Digest,
) {
    let tree2 = stage_tree(
        cas,
        &[("README.md", b"base\n"), ("notes.txt", b"notes, revised\n")],
    );
    let body2 = spawn_host::format_commit_body(
        "spawn-test <spawn@localhost> 1001 +0000",
        "spawn-test <spawn@localhost> 1001 +0000",
        "main moves\n",
    );
    cas.publish_snapshot(
        ledger,
        &PublishRequest {
            project: "proj-resume",
            ref_name: "main",
            kind: D6RefKind::Main,
            expected_ref: Some(main_v1),
            tree: &tree2,
            parents: std::slice::from_ref(main_v1),
            commit_body: &body2,
            created_at_ms: 1_001_000,
            reason: "main moves",
            landing_task_id: Some(1),
        },
    )
    .expect("land main");
}

fn submit(store: &MemoryStore, key: &str, action: CommandAction) {
    store
        .submit(
            &Principal::new("tester").expect("valid principal"),
            &Submission {
                agent_id: AgentId::new("agent_one").expect("valid agent"),
                session_id: SessionId::new("session_one").expect("valid session"),
                idempotency_key: IdempotencyKey::new(key).expect("valid key"),
                action,
            },
        )
        .expect("submit succeeds");
}

fn events(store: &MemoryStore) -> Vec<NewEvent> {
    store
        .read_global(GlobalPosition(0), 500)
        .expect("read succeeds")
        .into_iter()
        .map(|record| record.event)
        .collect()
}

fn settle_start(bridge: &mut Bridge, clock: &ManualClock, step: &str) {
    bridge.tick().expect(step);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while bridge.starts_pending() && std::time::Instant::now() < deadline {
        clock.advance(std::time::Duration::from_millis(25));
        std::thread::sleep(std::time::Duration::from_millis(25));
        bridge.tick().expect(step);
    }
}

#[test]
fn mains_copies_are_back_after_a_resume_remounts_the_workspace() {
    let base = std::env::temp_dir().join(format!("spawn-resume-copies-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let root = base.join("work");
    fs::create_dir_all(&root).expect("root");
    let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).expect("cas"));
    let ledger = Arc::new(InMemoryRefLedger::new());
    let main_v1 = seed_main(
        &cas,
        &ledger,
        "proj-resume",
        &[("README.md", b"base\n"), ("notes.txt", b"notes\n")],
    );
    let workspaces = Arc::new(D6Workspace::new(
        "proj-resume",
        &root,
        Arc::clone(&cas),
        Arc::clone(&ledger),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    ));

    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let memory = Arc::new(MemoryStore::new("shop", clock.clone()));
    for command in 1..=4 {
        let execution = ExecutionId::for_command(CommandId(command));
        memory.set_pane(&TerminalName::for_execution(&execution), READY);
    }
    let mut bridge = Bridge::new(
        memory.clone(),
        memory.clone(),
        workspaces.clone(),
        memory.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());

    submit(
        &memory,
        "key_start",
        CommandAction::Start {
            engine: ENGINE.to_string(),
            prompt: "work".to_string(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        },
    );
    settle_start(&mut bridge, &clock, "start");
    let directory: PathBuf = root.join("agent_one");
    assert!(directory.is_dir(), "mounted: {:?}", events(&memory));
    assert_eq!(memory.submitted_held().len(), 1, "the prompt was typed");
    let workspace =
        WorkspaceId::new(format!("agent_one:{}", directory.display())).expect("valid workspace");

    // The agent deletes notes.txt (checkpointed); main changes it.
    fs::remove_file(directory.join("notes.txt")).expect("delete");
    workspaces.commit(&workspace, "work").expect("checkpoint");
    advance_main_notes(&cas, &ledger, &main_v1);
    // The integrator's conflict verdict merges main into the idle workspace.
    assert_eq!(
        workspaces.merge_base(&workspace).expect("merge"),
        BaseMerge::Conflicted {
            files: vec!["notes.txt".to_string()],
            marked: false,
        }
    );
    let copy = directory.join(MAIN_COPIES).join("notes.txt");
    assert_eq!(fs::read_to_string(&copy).expect("copy"), "notes, revised\n");

    // The engine is lost (here: stopped) and the workspace unmounted.
    submit(&memory, "key_stop", CommandAction::Stop {});
    for _ in 0..4 {
        bridge.tick().expect("stop");
        clock.advance(std::time::Duration::from_secs(5));
        if !directory.exists() {
            break;
        }
    }
    assert!(!directory.exists(), "unmounted: {:?}", events(&memory));

    // The revision goes by a resume, into a freshly mounted workspace.
    submit(
        &memory,
        "key_resume",
        CommandAction::Resume {
            prompt: Some("resolve the conflict".to_string()),
            model: None,
        },
    );
    settle_start(&mut bridge, &clock, "resume");
    assert!(directory.is_dir(), "mounted again: {:?}", events(&memory));
    assert!(
        !directory.join("notes.txt").exists(),
        "the branch as it was"
    );
    assert_eq!(
        fs::read_to_string(&copy).expect("main's copy is back after the remount"),
        "notes, revised\n"
    );
    assert_eq!(
        memory.submitted_held().len(),
        2,
        "the resume's prompt was typed"
    );
    let _ = fs::remove_dir_all(&base);
}
