#![cfg(test)]

//! A contracted task's context is written into its workspace, as the
//! canonical bytes its digests name, only where it differs, only for the
//! task being delivered or held (never a queued sibling's over it), and
//! never with a record missing: a write that fails holds the delivery. A
//! start into a workspace not mounted yet is sent only when the store
//! holds every record (the Bridge's start hook writes them,
//! `start_hook.rs`). The records of a closed task are unpinned once their
//! pin has aged.

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use spawn_core::command::CommandAction;
use spawn_core::coord::{Canonical, ContextBundle, Invariant, Sha256};
use spawn_core::mission::TaskState;
use spawn_postgres::HeldContract;

use super::super::before_send::prepare;
use super::super::context_files::{PIN_GRACE, materialize, referenced, sweep_pins, write_held};
use super::super::mounts::Mount;
use super::super::rows::TaskRow;
use super::super::stub::{CONTRACT_FILE, STUB_CAP, record_file};
use super::stub::held;
use super::{bare, task, work};
use crate::coord_store::cas::ContextCas;
use crate::dispatch::Order;

/// A directory under the system's temporary one, removed when dropped.
pub(super) struct Scratch(pub(super) std::path::PathBuf);

impl Scratch {
    pub(super) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("spawn-coord-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn store(scratch: &Scratch) -> ContextCas {
    ContextCas::new(spawn_cas::Store::open(scratch.0.join("cas")).expect("a store"))
}

/// A bundle of the mission `mission` naming nothing (`tag`, its goal, makes
/// each its own).
pub(super) fn bundle(mission: i64, tag: &str) -> ContextBundle {
    ContextBundle {
        mission,
        through_event: 0,
        goal: Sha256::of(tag.as_bytes()),
        invariants: BTreeSet::new(),
        facts: BTreeSet::new(),
        decisions: BTreeSet::new(),
        siblings: BTreeSet::new(),
    }
}

/// The golden contract for `task`, its bundle and protected list (`tag`
/// makes each task's its own) put in `cas`.
pub(super) fn stored(cas: &ContextCas, task: i64, tag: &str) -> HeldContract {
    let mut held = held(task, None);
    held.contract.context.bundle = cas
        .put(&bundle(held.contract.mission, tag))
        .expect("put the bundle");
    let list = cas
        .put_bytes(format!("# {tag}\nweb/public/\n").as_bytes())
        .expect("put the list");
    held.contract
        .invariants
        .retain(|invariant| !matches!(invariant, Invariant::ProtectedPathsUntouched { .. }));
    held.contract
        .invariants
        .insert(Invariant::ProtectedPathsUntouched { list });
    held.digest = held.contract.digest().expect("a digest");
    held
}

/// Task `id`, in `state`, under `held`.
pub(super) fn contracted(id: i64, state: TaskState, held: HeldContract) -> TaskRow {
    let mut row = task(id, state, "resident");
    row.contract = Some(held);
    row
}

#[test]
fn the_contract_and_every_record_it_names_are_written_into_the_workspace() {
    let scratch = Scratch::new("materialize");
    let cas = store(&scratch);
    let held = stored(&cas, 612, "one");
    let row = contracted(612, TaskState::Delivered, held.clone());
    let workspace = scratch.0.join("agent_worker_612");
    std::fs::create_dir_all(&workspace).expect("a workspace");
    materialize(&workspace, &row, &cas, None).expect("written");
    let contract = std::fs::read(workspace.join(CONTRACT_FILE)).expect("contract.json");
    assert_eq!(
        Sha256::of(&contract),
        held.digest,
        "its sha256 is its digest"
    );
    assert_eq!(
        std::fs::read(workspace.join(record_file(&held.digest))).expect("record"),
        contract
    );
    for digest in referenced(&held) {
        let bytes = std::fs::read(workspace.join(record_file(&digest))).expect("a record");
        assert_eq!(Sha256::of(&bytes), digest);
    }
    // Again: nothing differs, nothing is written.
    let modified = || {
        std::fs::metadata(workspace.join(CONTRACT_FILE))
            .and_then(|meta| meta.modified())
            .expect("mtime")
    };
    let before = modified();
    std::thread::sleep(Duration::from_millis(20));
    materialize(&workspace, &row, &cas, None).expect("again");
    assert_eq!(before, modified());
    // A symlink the worker put in place is replaced, never followed.
    let outside = scratch.0.join("outside");
    std::fs::write(&outside, b"keep").expect("outside");
    std::fs::remove_file(workspace.join(CONTRACT_FILE)).expect("removed");
    std::os::unix::fs::symlink(&outside, workspace.join(CONTRACT_FILE)).expect("symlink");
    materialize(&workspace, &row, &cas, None).expect("replaced");
    assert_eq!(std::fs::read(&outside).expect("outside"), b"keep");
    assert_eq!(
        std::fs::read(workspace.join(CONTRACT_FILE)).expect("contract"),
        contract
    );
}

#[test]
fn a_forged_contract_or_a_record_the_store_lacks_writes_nothing() {
    let scratch = Scratch::new("refused-contract");
    let cas = store(&scratch);
    let workspace = scratch.0.join("agent_worker_612");
    std::fs::create_dir_all(&workspace).expect("a workspace");
    let mut forged = stored(&cas, 612, "forged");
    forged.digest = Sha256::of(b"another contract");
    assert!(
        materialize(
            &workspace,
            &contracted(612, TaskState::Delivered, forged),
            &cas,
            None
        )
        .is_err()
    );
    let other = stored(&cas, 612, "other");
    assert!(
        materialize(
            &workspace,
            &contracted(613, TaskState::Delivered, other),
            &cas,
            None
        )
        .is_err()
    );
    // The golden contract names a bundle and a list no store here holds.
    let missing = materialize(
        &workspace,
        &contracted(612, TaskState::Delivered, held(612, None)),
        &cas,
        None,
    );
    assert!(
        matches!(&missing, Err(why) if why.contains("does not hold")),
        "{missing:?}"
    );
    assert!(
        !workspace.join(CONTRACT_FILE).exists(),
        "nothing was written"
    );
}

/// The contract file in `workspace`.
pub(super) fn contract_in(workspace: &std::path::Path) -> Sha256 {
    Sha256::of(&std::fs::read(workspace.join(CONTRACT_FILE)).expect("contract.json"))
}

#[test]
fn a_queued_task_never_writes_over_the_context_of_the_task_its_resident_holds() {
    let scratch = Scratch::new("shared-resident");
    let cas = store(&scratch);
    let (held_a, held_b) = (stored(&cas, 1, "a"), stored(&cas, 2, "b"));
    let delivered = contracted(1, TaskState::Delivered, held_a.clone());
    let queued = contracted(2, TaskState::Assigned, held_b.clone());
    assert_eq!(
        delivered.agent_id, queued.agent_id,
        "one resident, one workspace"
    );
    let workspace = scratch.0.join(&delivered.agent_id);
    std::fs::create_dir_all(&workspace).expect("a workspace");
    let both = work(vec![delivered.clone(), queued.clone()]);
    assert!(write_held(None, &both, &bare(&scratch.0), Ok(&cas)).is_empty());
    assert_eq!(
        contract_in(&workspace),
        held_a.digest,
        "the held task's, never the queued one's"
    );

    // The queued task's own delivery writes its context, right before it goes.
    let mut order = Order {
        agent_id: queued.agent_id.clone(),
        session_id: queued.session_id.clone(),
        key: "deliver-2-0".to_string(),
        action: CommandAction::Input {
            text: "typed".to_string(),
            tags: Vec::new(),
        },
        task: Some(2),
    };
    let line = prepare(
        None,
        &both,
        order.task,
        &mut order.action,
        0,
        &Mount::At(workspace.clone()),
        || Ok(store(&scratch)),
    )
    .expect("written");
    assert_eq!(line.as_deref(), Some("deliver: task #2 context written"));
    assert_eq!(contract_in(&workspace), held_b.digest);
    let CommandAction::Input { text, .. } = &order.action else {
        panic!("an input");
    };
    assert!(
        text.len() <= STUB_CAP && text.contains(&held_b.digest.to_string()),
        "{text}"
    );

    // Two held at once: neither is written over the other.
    let mut second = delivered;
    second.id = 3;
    let lines = write_held(
        None,
        &work(vec![second, contracted(1, TaskState::Revise, held_a)]),
        &bare(&scratch.0),
        Ok(&cas),
    );
    assert!(
        matches!(lines.as_slice(), [line] if line.contains("no context written")),
        "{lines:?}"
    );
    assert_eq!(contract_in(&workspace), held_b.digest);
}

#[test]
fn a_context_that_cannot_be_written_holds_the_delivery() {
    let scratch = Scratch::new("write-fails");
    let cas = store(&scratch);
    let held = stored(&cas, 7, "seven");
    let row = contracted(7, TaskState::Assigned, held);
    let workspace = scratch.0.join(&row.agent_id);
    std::fs::create_dir_all(workspace.join(".spawn")).expect("a workspace");
    // A file where the context directory goes: nothing can be written.
    std::fs::write(workspace.join(".spawn/context"), b"in the way").expect("blocker");
    let mut order = Order {
        agent_id: row.agent_id.clone(),
        session_id: row.session_id.clone(),
        key: "deliver-7-0".to_string(),
        action: CommandAction::Input {
            text: "typed".to_string(),
            tags: Vec::new(),
        },
        task: Some(7),
    };
    let held_back = prepare(
        None,
        &work(vec![row]),
        order.task,
        &mut order.action,
        0,
        &Mount::At(workspace.clone()),
        || Ok(store(&scratch)),
    );
    assert!(held_back.is_err(), "{held_back:?}");
    assert!(
        matches!(&order.action, CommandAction::Input { text, .. } if text == "typed"),
        "the order is left as it was: it is not sent this pass"
    );
    let no_store = prepare(
        None,
        &work(vec![contracted(
            7,
            TaskState::Assigned,
            stored(&cas, 7, "seven"),
        )]),
        order.task,
        &mut order.action,
        0,
        &Mount::At(workspace.clone()),
        || Err("no store".to_string()),
    );
    assert_eq!(no_store, Err("no store".to_string()));
}

#[test]
fn a_closed_tasks_records_are_unpinned_once_their_pin_has_aged() {
    let scratch = Scratch::new("sweep");
    let cas = store(&scratch);
    let digest = cas.put_bytes(b"spawn-context-v1\n{}").expect("put");
    for task in [1, 2, 3] {
        cas.pin_task(task, &[digest]).expect("pinned");
    }
    let mut accepted_gated = task(2, TaskState::Accepted, "ephemeral");
    accepted_gated.gated = true;
    let rows = vec![task(1, TaskState::Delivered, "ephemeral"), accepted_gated];
    let now = SystemTime::now();
    assert!(
        sweep_pins(&cas, &rows, now).is_empty(),
        "every pin is fresh"
    );
    let later = now + PIN_GRACE + Duration::from_secs(1);
    assert_eq!(
        sweep_pins(&cas, &rows, later),
        ["deliver: task #3 is closed: its context records are unpinned"]
    );
    let tasks: Vec<i64> = cas
        .pinned_tasks()
        .expect("pins")
        .into_iter()
        .map(|(task, _)| task)
        .collect();
    assert_eq!(
        tasks,
        [1, 2],
        "open tasks keep theirs, a gated acceptance too"
    );
}

/// A start of the brief-only text `brief`, as the dispatcher orders it.
pub(super) fn start(brief: &str) -> CommandAction {
    CommandAction::Start {
        engine: "claude".to_string(),
        prompt: brief.to_string(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: None,
    }
}

#[test]
fn a_start_into_a_workspace_not_yet_mounted_waits_for_a_record_the_store_lacks() {
    let scratch = Scratch::new("unmounted");
    let cas = store(&scratch);
    let workspace = scratch.0.join("agent_worker_7");
    // The golden contract names a bundle and a list this store lacks.
    let lacking = work(vec![contracted(7, TaskState::Assigned, held(7, None))]);
    let mut action = start("brief");
    let held_back = prepare(
        None,
        &lacking,
        Some(7),
        &mut action,
        0,
        &Mount::Absent,
        || Ok(store(&scratch)),
    );
    assert!(
        matches!(&held_back, Err(why) if why.contains("does not hold")),
        "{held_back:?}"
    );
    assert_eq!(action, start("brief"), "the order is left as it was");

    // Every record held: it goes; its start hook writes them once mounted.
    let whole = stored(&cas, 7, "seven");
    let line = prepare(
        None,
        &work(vec![contracted(7, TaskState::Assigned, whole.clone())]),
        Some(7),
        &mut action,
        0,
        &Mount::Absent,
        || Ok(store(&scratch)),
    )
    .expect("sent");
    assert_eq!(line, None, "nothing written where nothing is mounted");
    assert!(!workspace.exists());
    let CommandAction::Start { prompt, .. } = &action else {
        panic!("a start");
    };
    assert!(
        prompt.len() <= STUB_CAP
            && prompt.contains(&whole.digest.to_string())
            && !prompt.contains("wait and read it again"),
        "{prompt}"
    );
}
