#![cfg(test)]

//! A worker admitted to D6's L1 tier has its workspace mounted under the
//! `tmpfs` root, not the workspace root: its context is written there (by
//! an order's preparation and by every pass), its delivery is marked
//! there, and its report and handoff are read there: a handoff written in
//! L1 is sealed against the worker's D6 checkpoint and taken, and its task
//! is then one the gate may judge, its contract fixed until it is sent
//! back. A task typed into a worker whose workspace is mounted nowhere is
//! held: nothing else would write its context before the worker reads the
//! text.

use spawn_cas::{Digest, Tree, TreeEntry, TreeEntryKind};
use spawn_core::command::CommandAction;
use spawn_core::coord::{Invariant, LeaseMode, LeasePath, RepoPath, Text};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::EventLog;
use spawn_host::{CasMerkleStore, D6RefKind, PublishRequest, PublishedSnapshot};
use spawn_postgres::HeldContract;

use super::super::REPORT;
use super::super::before_send::prepare;
use super::super::context_files::write_held;
use super::super::mounts::{Mount, Mounts};
use super::super::reports::{delivery_mark, mark_delivery};
use super::super::rows::TaskRow;
use super::super::stub::{CONTRACT_FILE, HANDOFF};
use super::context_files::{Scratch, contract_in, contracted, store, stored};
use super::stub::held;
use super::{Db, bare, collect_mounted, delivered_task, work};
use crate::dispatch::Order;
use crate::sources::PostgresRefLedger;

/// A workspace root and an L1 `tmpfs` root under `scratch`, and the
/// workspaces of both.
fn roots(scratch: &Scratch) -> (std::path::PathBuf, std::path::PathBuf, Mounts) {
    let (root, l1) = (scratch.0.join("workspaces"), scratch.0.join("tmpfs"));
    std::fs::create_dir_all(&root).expect("the workspace root");
    std::fs::create_dir_all(&l1).expect("the tmpfs root");
    let mounts = Mounts::new(root.clone(), Some(l1.clone()));
    (root, l1, mounts)
}

/// `text` typed into resident `core`'s session for task `task`.
fn typed(task: i64, text: &str) -> Order {
    Order {
        agent_id: "agent_resident_core".to_string(),
        session_id: "session_resident_core".to_string(),
        key: format!("deliver-{task}-0"),
        action: CommandAction::Input {
            text: text.to_string(),
            tags: Vec::new(),
        },
        task: Some(task),
    }
}

#[test]
fn a_workspace_is_found_under_the_root_first_then_in_l1_or_nowhere() {
    let scratch = Scratch::new("l1-dir");
    let (root, l1, mounts) = roots(&scratch);
    assert_eq!(mounts.mount("agent_resident_core"), Mount::Absent);
    assert_eq!(mounts.dir("agent_resident_core"), None);
    let in_l1 = l1.join("agent_resident_core");
    std::fs::create_dir_all(&in_l1).expect("an L1 mount");
    assert_eq!(mounts.mount("agent_resident_core"), Mount::At(in_l1));
    assert_eq!(
        bare(&root).mount("agent_resident_core"),
        Mount::Absent,
        "with no L1 root, a workspace in L1 is not found"
    );
    let under_root = root.join("agent_resident_core");
    std::fs::create_dir_all(&under_root).expect("a workspace under the root");
    assert_eq!(mounts.dir("agent_resident_core"), Some(under_root));
    assert_eq!(mounts.root(), root.as_path());
}

#[test]
fn a_task_typed_into_a_worker_mounted_in_l1_has_its_context_written_there() {
    let scratch = Scratch::new("l1-input");
    let cas = store(&scratch);
    let (root, l1, mounts) = roots(&scratch);
    let workspace = l1.join("agent_resident_core");
    std::fs::create_dir_all(&workspace).expect("an L1 mount");
    let whole = stored(&cas, 7, "seven");
    let tasks = work(vec![contracted(7, TaskState::Assigned, whole.clone())]);
    let mut order = typed(7, "typed");
    let line = prepare(
        None,
        &tasks,
        order.task,
        &mut order.action,
        0,
        &mounts.mount(&order.agent_id),
        || Ok(store(&scratch)),
    )
    .expect("written");
    assert_eq!(line.as_deref(), Some("deliver: task #7 context written"));
    assert_eq!(contract_in(&workspace), whole.digest);
    assert!(
        !root
            .join("agent_resident_core")
            .join(CONTRACT_FILE)
            .exists(),
        "nothing under the workspace root"
    );

    // Its delivery is marked in L1 too.
    mark_delivery(&mounts, &order).expect("marked");
    assert!(
        workspace
            .join(delivery_mark("deliver-7-0").as_path())
            .is_file()
    );

    // A pass writes the context of the task it holds into L1.
    let scratch_held = Scratch::new("l1-held");
    let (_, held_l1, held_mounts) = roots(&scratch_held);
    let held_workspace = held_l1.join("agent_resident_core");
    std::fs::create_dir_all(&held_workspace).expect("an L1 mount");
    let delivered = work(vec![contracted(7, TaskState::Delivered, whole.clone())]);
    assert!(write_held(None, &delivered, &held_mounts, Ok(&cas)).is_empty());
    assert_eq!(contract_in(&held_workspace), whole.digest);
}

#[test]
fn a_task_typed_into_a_worker_mounted_nowhere_is_held() {
    let scratch = Scratch::new("l1-absent");
    let cas = store(&scratch);
    let (_, _, mounts) = roots(&scratch);
    let tasks = work(vec![contracted(
        7,
        TaskState::Assigned,
        stored(&cas, 7, "seven"),
    )]);
    let mut order = typed(7, "typed");
    let mount = mounts.mount(&order.agent_id);
    assert_eq!(mount, Mount::Absent);
    let held_back = prepare(
        None,
        &tasks,
        order.task,
        &mut order.action,
        0,
        &mount,
        || Ok(store(&scratch)),
    );
    assert!(
        matches!(&held_back, Err(why) if why.contains("mounted nowhere")),
        "{held_back:?}"
    );
    assert_eq!(
        order.action,
        typed(7, "typed").action,
        "the order is left as it was: it is not sent this pass"
    );
}

#[test]
fn a_contracted_tasks_report_is_read_in_its_workers_l1_mount() {
    let db = Db::new("l1_report");
    let (mut task, facts, root) = delivered_task(&db, "l1");
    task.contract = Some(held(task.id, None));
    let l1 = root.join("tmpfs");
    std::fs::create_dir_all(&l1).expect("the tmpfs root");
    let workspace = l1.join(&task.agent_id);
    std::fs::rename(root.join(&task.agent_id), &workspace).expect("mounted in L1");
    std::fs::write(workspace.join(REPORT), "## Outcome\ndone\n").expect("a prose report");

    // Under the root alone, the workspace is not found: nothing is read.
    assert_eq!(
        collect_mounted(&db, &task, &facts, &bare(&root)),
        Vec::<String>::new()
    );
    assert!(db.notes(&task.session_id).is_empty());

    // In L1 it is: its prose is refused, and its worker told.
    let lines = collect_mounted(&db, &task, &facts, &Mounts::new(root.clone(), Some(l1)));
    assert!(
        matches!(lines.as_slice(), [line] if line.contains("handoff not taken")),
        "{lines:?}"
    );
    assert_eq!(db.notes(&task.session_id).len(), 1);
    assert_eq!(db.task(task.id).0, "delivered");
    let _ = std::fs::remove_dir_all(&root);
}

/// One D6 commit of `files` (each at the tree's root) on `ref_name` of
/// `kind`, after `parents`, published into `cas` and the ledger.
fn publish(
    cas: &CasMerkleStore,
    ledger: &PostgresRefLedger,
    (kind, ref_name): (D6RefKind, &str),
    files: &[(&str, &str)],
    parents: &[Digest],
) -> PublishedSnapshot {
    let entries: Vec<TreeEntry> = files
        .iter()
        .map(|(name, text)| {
            let (blob, size) = cas.put_bytes_blob(text.as_bytes()).expect("a blob");
            TreeEntry {
                kind: TreeEntryKind::File,
                name: name.as_bytes().to_vec(),
                id: blob.as_bytes(),
                size,
            }
        })
        .collect();
    let tree = cas
        .put_tree_cached(&Tree::from_entries(entries).expect("a tree"))
        .expect("put the tree");
    let author = "Spawn Test <test@spawn.local> 1700000000 +0000";
    let body = spawn_host::format_commit_body(author, author, &format!("{ref_name}\n"));
    cas.publish_snapshot(
        ledger,
        &PublishRequest {
            project: "l1",
            ref_name,
            kind,
            expected_ref: None,
            tree: &tree,
            parents,
            commit_body: &body,
            created_at_ms: 1_700_000_000_000,
            reason: ref_name,
            landing_task_id: None,
        },
    )
    .expect("published")
}

/// Task `task`'s first contract on its mission's repository, from the
/// commit `base`, leasing `a.rs` alone and checking only its leases.
fn contract_on(db: &Db, task: &TaskRow, base: &str) -> HeldContract {
    let source: String = db
        .client()
        .query_one(
            "select sources ->> 0 from mission_missions where id = $1",
            &[&task.mission_id],
        )
        .expect("the mission")
        .get(0);
    let mut contract = held(task.id, None).contract;
    contract.mission = task.mission_id;
    contract.source = Text::new(source).expect("a source");
    contract.base.commit = CommitId::new(base).expect("a commit");
    contract.leases = [spawn_core::coord::FileLockLease {
        path: LeasePath::File(RepoPath::new("a.rs").expect("a path")),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    contract.invariants.retain(|invariant| {
        !matches!(
            invariant,
            Invariant::ProtectedPathsUntouched { .. } | Invariant::RegistryCoversFiles {}
        )
    });
    db.store.task_contract(&contract).expect("contracted");
    db.store
        .task_contract_held(task.id)
        .expect("read")
        .expect("held")
}

/// The checkpoint `commit` of `task`'s worker, as the Bridge records it.
fn checkpoint(db: &Db, task: &TaskRow, commit: &str) {
    db.store
        .append(NewEvent {
            agent_id: AgentId::new(task.agent_id.clone()).expect("an agent"),
            session_id: SessionId::new(task.session_id.clone()).expect("a session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("commit:{commit}")),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: ArtifactRef {
                    project: "l1".to_string(),
                    branch: BranchName::new(task.agent_id.clone()).expect("a branch"),
                    commit: CommitId::new(commit).expect("a commit"),
                },
                files: Vec::new(),
            },
        })
        .expect("a checkpoint");
}

#[test]
fn a_handoff_written_in_l1_is_sealed_taken_and_its_task_left_to_the_gate() {
    let db = Db::new("l1_sealed");
    let (mut task, mut facts, root) = delivered_task(&db, "l1sealed");
    db.client()
        .execute(
            "select spawn_mission_configure($1, $2, 'gate', null, null)",
            &[&task.mission_id, &"/tmp/gate.sh"],
        )
        .expect("a gate that accepts");
    let cas_dir = crate::config::D6RuntimeConfig::from_env()
        .expect("the D6 configuration")
        .effective_cas_dir(&root);
    let cas = CasMerkleStore::open(&cas_dir).expect("the D6 store");
    let ledger = PostgresRefLedger::new(std::sync::Arc::clone(&db.store));
    let base = publish(
        &cas,
        &ledger,
        (D6RefKind::Main, "main"),
        &[("a.rs", "one\n")],
        &[],
    );
    let turn = publish(
        &cas,
        &ledger,
        (D6RefKind::Branch, &task.agent_id),
        &[("a.rs", "two\n")],
        &[base.snapshot],
    );
    let held = contract_on(&db, &task, &base.git_oid.to_string());
    checkpoint(&db, &task, &turn.git_oid.to_string());
    facts.checkpoint = Some(turn.git_oid.to_string());
    task.contract = Some(held.clone());

    // The worker's workspace is in L1, its handoff there.
    let l1 = root.join("tmpfs");
    std::fs::create_dir_all(&l1).expect("the tmpfs root");
    let workspace = l1.join(&task.agent_id);
    std::fs::rename(root.join(&task.agent_id), &workspace).expect("mounted in L1");
    let draft = format!(
        "{{\"contract\":\"{}\",\"outcome\":{{\"type\":\"done\"}},\"summary\":\"a.rs says two\",\
         \"facts\":[],\"artifacts\":[],\"open\":[]}}",
        held.digest
    );
    std::fs::write(workspace.join(HANDOFF), draft).expect("a handoff draft");

    let lines = collect_mounted(&db, &task, &facts, &Mounts::new(root.clone(), Some(l1)));
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("task #{} reported, handoff", task.id))),
        "{lines:?}"
    );
    assert_eq!(db.task(task.id).0, "reported");

    // The gate may judge it: its report is sealed under its latest contract.
    let gated = db.store.gated_missions().expect("the gated read");
    let row = gated
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|mission| mission["tasks"].as_array().cloned().unwrap_or_default())
        .find(|row| row["id"] == task.id)
        .expect("the task in its gated mission");
    assert_eq!(row["state"], "reported");
    assert_eq!(row["unsealed"], false, "{row}");

    // Its contract stays the one its report passed until it is sent back.
    let mut next = held.contract.clone();
    next.revision += 1;
    next.goal = Text::new("Another goal").expect("a goal");
    let refused = db.store.task_contract(&next).expect_err("reported");
    assert!(
        refused.to_string().contains("send it back first"),
        "{refused}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
