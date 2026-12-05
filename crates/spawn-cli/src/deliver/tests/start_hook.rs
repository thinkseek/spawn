#![cfg(test)]

//! The Bridge's start hook on a real PostgreSQL: in the workspace a
//! dispatcher's start mounted, the context of the task the start carries
//! out is written before the launch, for that task only; a start rendered
//! under an earlier revision, or brief-only before a first contract came,
//! writes nothing and fails, and so does one whose first line names an
//! earlier revision however its body quotes the latest; a restart and a
//! lost execution's resume restore the context of the contracted task they
//! work on; a record the store lacks fails the start. And what a start
//! carries out, read from its key, and a contracted task's restart prompt,
//! without a database.

use serde_json::json;
use spawn_core::command::{Claimed, CommandAction, Submission};
use spawn_core::coord::{Canonical, Sha256, Text};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::{CommandQueue, StartWorkspaceHook};
use spawn_postgres::HeldContract;

use super::super::REPORT;
use super::super::binding::{Launched, delivered_task, launched};
use super::super::context_files::referenced;
use super::super::prompts::restart_prompt;
use super::super::rows::Restart;
use super::super::start_hook::context_start_hook;
use super::super::stub::{CONTRACT_FILE, HANDOFF, STUB_CAP, binding, record_file};
use super::context_files::{Scratch, contract_in, contracted, start, store, stored};
use super::stub::held;
use super::{Db, task};
use crate::coord_store::cas::ContextCas;
use crate::dispatch::DISPATCHER;
use crate::recover::RECOVERER;

/// The repository the tasks here are worked in: their mission's source.
const REPO: &str = "/tmp/spawn-hook-repo";

/// The logins whose commands the hook prepares workspaces for, as the
/// runtime wires it.
pub(super) const TRUSTED: &[&str] = &[DISPATCHER, RECOVERER];

#[test]
fn a_starts_key_names_the_task_it_carries_out_or_else_its_session() {
    for (key, task) in [
        ("deliver-612-0", Some(612)),
        ("deliver-612-3-retry-2", Some(612)),
        ("deliver-612-1-moved-9182", Some(612)),
        ("deliver-612-1-moved-", None),
        ("deliver-612-1-moved-x", None),
        ("deliver-612-1-retry-x", None),
        ("deliver-x-0", None),
        ("handoff-refused-612-1", None),
        ("start-1", None),
    ] {
        assert_eq!(delivered_task(key), task, "{key}");
    }
    assert_eq!(launched("deliver-612-0-retry-1"), Launched::Task(612));
    assert_eq!(launched("restart-612-2"), Launched::Task(612));
    for key in [
        "dispatch-resume-exec_9",
        "restart-612-2-stop",
        "restart-x-1",
        "start-1",
    ] {
        assert_eq!(launched(key), Launched::Session, "{key}");
    }
}

#[test]
fn a_contracted_tasks_restart_prompt_is_its_bounded_stub_asking_for_the_handoff() {
    let under = held(612, None);
    let row = contracted(612, TaskState::Delivered, under.clone());
    let restart = Restart {
        n: 2,
        execution_id: Some("exec_1".to_string()),
        by: Some("the supervisor".to_string()),
        reason: Some("it hung on a test ".repeat(60)),
    };
    let prompt = restart_prompt(&row, &restart);
    assert!(prompt.len() <= STUB_CAP, "{} bytes", prompt.len());
    assert!(
        prompt.starts_with(&format!("{}\n\n", binding(612, row.mission_id, &under))),
        "its first line names the contract it was rendered under: {prompt}"
    );
    assert!(
        prompt
            .split_once("\n\n")
            .is_some_and(|(_, rest)| rest.starts_with("[Task #612 restarted")),
        "{prompt}"
    );
    assert!(
        prompt.contains(HANDOFF) && !prompt.contains(REPORT),
        "{prompt}"
    );
    let plain = task(612, TaskState::Delivered, "resident");
    assert!(
        restart_prompt(&plain, &restart).contains(REPORT),
        "a brief-only task's restart still asks for its report"
    );
}

/// A mission of `db` on [`REPO`] and an ephemeral task of it per label.
pub(super) fn tasks<const N: usize>(db: &Db, labels: [&str; N]) -> (i64, [i64; N]) {
    let mission = db
        .store
        .mission_add("Hooked", &json!([REPO]), "human")
        .expect("a mission");
    let ids = labels.map(|label| {
        db.store
            .task_assign(mission, "ephemeral", label, "brief", "default")
            .expect("a task")
    });
    (mission, ids)
}

/// Task `task` of `mission` contracted in `db` with no leases, on its
/// repository, its records put in `cas` (`tag` makes them its own).
pub(super) fn contracted_in(
    db: &Db,
    cas: &ContextCas,
    mission: i64,
    task: i64,
    tag: &str,
) -> HeldContract {
    let mut held = stored(cas, task, tag);
    held.contract.mission = mission;
    held.contract.source = Text::new(REPO).expect("a source");
    held.contract.leases.clear();
    held.digest = held.contract.digest().expect("a digest");
    db.store.task_contract(&held.contract).expect("recorded");
    held
}

/// `prior`'s next revision, its goal changed, recorded in `db`.
pub(super) fn revised(db: &Db, prior: &HeldContract) -> HeldContract {
    let mut next = prior.clone();
    next.revision += 1;
    next.contract.revision = next.revision;
    next.contract.goal = Text::new("A revised goal").expect("a goal");
    next.digest = next.contract.digest().expect("a digest");
    db.store.task_contract(&next.contract).expect("revised");
    next
}

/// A prompt rendered for task `task` under `held`: its stub's first line
/// names the contract.
pub(super) fn bound(task: i64, held: &HeldContract) -> String {
    format!(
        "{}\n\nRead the contract first.",
        binding(task, held.contract.mission, held)
    )
}

/// The start `principal` submits under `key` into `session`, with
/// `prompt`, as the Bridge claims it.
fn claimed(db: &Db, principal: &str, key: &str, session: &str, prompt: &str) -> Claimed {
    claimed_with(db, principal, key, session, &start(prompt))
}

/// The command `principal` submits under `key` into `session`, `action`,
/// as the Bridge claims it.
pub(super) fn claimed_with(
    db: &Db,
    principal: &str,
    key: &str,
    session: &str,
    action: &CommandAction,
) -> Claimed {
    let agent_id = AgentId::new("agent_worker_hook").expect("an agent");
    let session_id = SessionId::new(session).expect("a session");
    let command_id = db
        .store
        .submit(
            &Principal::new(principal).expect("a principal"),
            &Submission {
                agent_id: agent_id.clone(),
                session_id: session_id.clone(),
                idempotency_key: IdempotencyKey::new(key).expect("a key"),
                action: action.clone(),
            },
        )
        .expect("submitted");
    Claimed {
        command_id,
        attempt: 1,
        agent_id,
        session_id,
        principal: principal.to_string(),
        created_at_ms: 0,
        action: serde_json::to_value(action).expect("its action"),
    }
}

/// A fresh workspace `name` under `scratch`, as a mount makes it.
pub(super) fn mounted(scratch: &Scratch, name: &str) -> std::path::PathBuf {
    let workspace = scratch.0.join(name);
    std::fs::create_dir_all(&workspace).expect("the mounted workspace");
    workspace
}

/// The session task `task` runs in.
pub(super) fn session_of(db: &Db, task: i64) -> String {
    db.client()
        .query_one(
            "select session_id from mission_tasks where id = $1",
            &[&task],
        )
        .expect("the task")
        .get(0)
}

#[test]
fn the_start_hook_writes_the_context_of_its_commands_task_only() {
    let db = Db::new("start_hook");
    let scratch = Scratch::new("start-hook");
    let cas = store(&scratch);
    let (mission, [started, queued, brief_only]) = tasks(&db, ["started", "queued", "brief"]);
    let held = contracted_in(&db, &cas, mission, started, "started");
    let other = contracted_in(&db, &cas, mission, queued, "queued");
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let workspace = mounted(&scratch, "agent_worker_hook");
    let key = format!("deliver-{started}-0-retry-1");
    let claim = claimed(
        &db,
        DISPATCHER,
        &key,
        "session_worker_hook",
        &bound(started, &held),
    );
    hook.before_launch(&claim, &workspace).expect("written");
    assert_eq!(contract_in(&workspace), held.digest);
    for digest in referenced(&held) {
        let bytes = std::fs::read(workspace.join(record_file(&digest))).expect("a record");
        assert_eq!(Sha256::of(&bytes), digest);
    }
    for digest in referenced(&other).into_iter().chain([other.digest]) {
        assert!(
            !workspace.join(record_file(&digest)).exists(),
            "never the queued task's {digest}"
        );
    }

    // A brief-only task's delivery, a command of no delivery whose session
    // holds nothing and a delivery's key under another login need nothing,
    // and write nothing.
    let elsewhere = mounted(&scratch, "agent_worker_other");
    for (key, principal) in [
        (format!("deliver-{brief_only}-0"), DISPATCHER),
        ("start-hook-1".to_string(), DISPATCHER),
        (format!("deliver-{queued}-0"), "tester"),
    ] {
        let claim = claimed(&db, principal, &key, "session_worker_hook", "a brief");
        hook.before_launch(&claim, &elsewhere)
            .expect("nothing to write");
        assert!(!elsewhere.join(CONTRACT_FILE).exists(), "{key}");
    }
}

#[test]
fn a_start_rendered_under_an_earlier_revision_or_brief_only_writes_nothing_and_fails() {
    let db = Db::new("start_hook_bound");
    let scratch = Scratch::new("start-hook-bound");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [revising, attached]) = tasks(&db, ["revising", "attached"]);

    // Queued under revision 1; revision 2 comes before the mount.
    let first = contracted_in(&db, &cas, mission, revising, "revising");
    let queued = claimed(
        &db,
        DISPATCHER,
        &format!("deliver-{revising}-0"),
        "session_worker_hook",
        &bound(revising, &first),
    );
    let second = revised(&db, &first);
    let workspace = mounted(&scratch, "agent_worker_revising");
    let stale = hook
        .before_launch(&queued, &workspace)
        .expect_err("rendered under revision 1");
    assert!(stale.contains("another contract"), "{stale}");
    assert!(!workspace.join(CONTRACT_FILE).exists(), "nothing written");
    // Its retry, rendered under revision 2, starts with revision 2's files.
    let retry = claimed(
        &db,
        DISPATCHER,
        &format!("deliver-{revising}-0-retry-1"),
        "session_worker_hook",
        &bound(revising, &second),
    );
    hook.before_launch(&retry, &workspace)
        .expect("rendered under the latest");
    assert_eq!(contract_in(&workspace), second.digest);

    // Queued brief-only; a first contract comes before the mount.
    let brief = claimed(
        &db,
        DISPATCHER,
        &format!("deliver-{attached}-0"),
        "session_worker_hook",
        "New task: the whole brief.",
    );
    contracted_in(&db, &cas, mission, attached, "attached");
    let fresh = mounted(&scratch, "agent_worker_attached");
    let unbound = hook
        .before_launch(&brief, &fresh)
        .expect_err("rendered brief-only");
    assert!(unbound.contains("or none"), "{unbound}");
    assert!(!fresh.join(CONTRACT_FILE).exists(), "nothing written");
}

#[test]
fn a_restart_and_a_lost_executions_resume_restore_the_context_before_launch() {
    let db = Db::new("start_hook_resume");
    let scratch = Scratch::new("start-hook-resume");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [t]) = tasks(&db, ["restarted"]);
    let held = contracted_in(&db, &cas, mission, t, "restarted");
    db.store.task_delivered(t, 1).expect("delivered");
    let session = session_of(&db, t);

    let mut row = contracted(t, TaskState::Delivered, held.clone());
    row.mission_id = mission;
    let restart = Restart {
        n: 1,
        execution_id: Some("exec_1".to_string()),
        by: None,
        reason: Some("hung".to_string()),
    };
    let after_restart = mounted(&scratch, "agent_worker_restarted");
    let claim = claimed(
        &db,
        DISPATCHER,
        &format!("restart-{t}-1"),
        &session,
        &restart_prompt(&row, &restart),
    );
    hook.before_launch(&claim, &after_restart)
        .expect("a restart restores its task's context");
    assert_eq!(contract_in(&after_restart), held.digest);

    let lost = "Spawn restarted your engine after it was lost. Check where you were and continue \
                your task.";
    let recovered = mounted(&scratch, "agent_worker_recovered");
    let claim = claimed(&db, DISPATCHER, "dispatch-resume-exec_1", &session, lost);
    hook.before_launch(&claim, &recovered)
        .expect("a recovery restores the context of the task its session holds");
    assert_eq!(contract_in(&recovered), held.digest);

    // A store lacking the records fails the recovery, and writes nothing.
    let empty = Scratch::new("start-hook-resume-empty");
    store(&empty);
    let lacking = context_start_hook(db.store.clone(), empty.0.join("cas"), TRUSTED);
    let bare = mounted(&scratch, "agent_worker_bare");
    let claim = claimed(&db, DISPATCHER, "dispatch-resume-exec_2", &session, lost);
    let missing = lacking
        .before_launch(&claim, &bare)
        .expect_err("a record is missing");
    assert!(missing.contains("does not hold"), "{missing}");
    assert!(!bare.join(CONTRACT_FILE).exists(), "nothing written");
}

#[test]
fn a_start_whose_context_store_lacks_a_record_fails_and_writes_nothing() {
    let db = Db::new("start_hook_lacking");
    let scratch = Scratch::new("start-hook-lacking");
    store(&scratch);
    let elsewhere = Scratch::new("start-hook-elsewhere");
    let (mission, [t]) = tasks(&db, ["lacking"]);
    // Its records are in another store than the hook's.
    let held = contracted_in(&db, &store(&elsewhere), mission, t, "lacking");
    let workspace = mounted(&scratch, "agent_worker_hook");
    let claim = claimed(
        &db,
        DISPATCHER,
        &format!("deliver-{t}-0"),
        "session_worker_hook",
        &bound(t, &held),
    );
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let lacking = hook
        .before_launch(&claim, &workspace)
        .expect_err("a record is missing");
    assert!(lacking.contains("does not hold"), "{lacking}");
    assert!(!workspace.join(CONTRACT_FILE).exists(), "nothing written");
    let nowhere = context_start_hook(db.store.clone(), scratch.0.join("nowhere"), TRUSTED);
    assert!(
        nowhere.before_launch(&claim, &workspace).is_err(),
        "no context store: the start fails"
    );
}

#[test]
fn a_start_whose_first_line_names_an_earlier_revision_fails_though_its_body_quotes_the_latest() {
    let db = Db::new("start_hook_fixed_line");
    let scratch = Scratch::new("start-hook-fixed-line");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [t]) = tasks(&db, ["quoted"]);
    let first = contracted_in(&db, &cas, mission, t, "quoted");
    let latest = revised(&db, &first);
    let current = binding(t, mission, &latest);
    for (case, prompt) in [
        (
            "an earlier revision first, the latest quoted in a note",
            format!(
                "{}\n\nYou are a worker.\n\nA note: {current}",
                binding(t, mission, &first)
            ),
        ),
        (
            "the latest on the second line",
            format!("You are a worker.\n{current}"),
        ),
        (
            "the latest after other words on the first line",
            format!("Quoted: {current}"),
        ),
    ] {
        let workspace = mounted(&scratch, &format!("agent_worker_{}", case.len()));
        let key = format!("deliver-{t}-0-retry-{}", case.len());
        let claim = claimed(&db, DISPATCHER, &key, "session_worker_hook", &prompt);
        let refused = hook
            .before_launch(&claim, &workspace)
            .expect_err("its first line is not the latest binding");
        assert!(refused.contains("another contract"), "{case}: {refused}");
        assert!(
            !workspace.join(CONTRACT_FILE).exists(),
            "{case}: nothing written"
        );
    }
    let workspace = mounted(&scratch, "agent_worker_latest");
    let claim = claimed(
        &db,
        DISPATCHER,
        &format!("deliver-{t}-1"),
        "session_worker_hook",
        &bound(t, &latest),
    );
    hook.before_launch(&claim, &workspace)
        .expect("its first line is the latest binding");
    assert_eq!(contract_in(&workspace), latest.digest);
}
