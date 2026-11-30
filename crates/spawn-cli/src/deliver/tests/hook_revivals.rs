#![cfg(test)]

//! The workspace hook on a real PostgreSQL, for what is not a dispatcher's
//! start: the liveness loop's start or resume of a worker holding a
//! contracted task opens with that contract's binding, and its start writes
//! the context before the launch, or fails when the contract was revised
//! since it was queued or the store lacks a record; a delivery typed into a
//! live worker is checked against the contract when it is typed and its
//! context written there, or it fails and nothing is; a brief-only
//! delivery, a nudge and another login's command need nothing.

use spawn_core::command::CommandAction;
use spawn_core::port::StartWorkspaceHook;

use super::super::before_send::text_of;
use super::super::binding::under_held_contract;
use super::super::start_hook::context_start_hook;
use super::super::stub::{CONTRACT_FILE, binding, claimed_binding};
use super::Db;
use super::context_files::{Scratch, contract_in, start, store};
use super::start_hook::{
    TRUSTED, bound, claimed_with, contracted_in, mounted, revised, session_of, tasks,
};
use crate::dispatch::DISPATCHER;
use crate::recover::RECOVERER;

/// The liveness loop's resume of an engine it lost.
fn resume(text: &str) -> CommandAction {
    CommandAction::Resume {
        prompt: Some(text.to_string()),
        model: None,
    }
}

/// `text` typed into a worker.
fn input(text: &str) -> CommandAction {
    CommandAction::Input {
        text: text.to_string(),
        tags: Vec::new(),
    }
}

const LOST: &str = "Spawn restarted your engine: it was lost. Continue your task.";

#[test]
fn a_revival_of_a_contracted_worker_names_its_contract_and_restores_its_context() {
    let db = Db::new("hook_revival");
    let scratch = Scratch::new("hook-revival");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [t, idle]) = tasks(&db, ["revived", "idle"]);
    let held = contracted_in(&db, &cas, mission, t, "revived");
    db.store.task_delivered(t, 1).expect("delivered");
    let session = session_of(&db, t);
    let line = binding(t, mission, &held);

    for (n, action) in [resume(LOST), start(LOST)].into_iter().enumerate() {
        let revived = under_held_contract(&db.store, &session, action).expect("bound");
        let text = text_of(&revived).expect("a text");
        assert_eq!(claimed_binding(text), Some(line.as_str()), "{text}");
        assert!(
            text.ends_with(LOST),
            "the revival's own text follows: {text}"
        );
        let workspace = mounted(&scratch, &format!("agent_worker_revived_{n}"));
        let claim = claimed_with(&db, RECOVERER, &format!("recover-{n}"), &session, &revived);
        hook.before_launch(&claim, &workspace)
            .expect("a revival restores its task's context");
        assert_eq!(contract_in(&workspace), held.digest);
    }

    // A session holding no contracted task is revived as it was asked.
    let unheld = session_of(&db, idle);
    assert_eq!(
        under_held_contract(&db.store, &unheld, resume(LOST)).expect("read"),
        resume(LOST)
    );
    // Another login's resume of the contracted worker writes nothing.
    let other = mounted(&scratch, "agent_worker_other");
    let human = claimed_with(&db, "human", "resume-by-hand", &session, &resume(LOST));
    hook.before_launch(&human, &other).expect("not trusted");
    assert!(!other.join(CONTRACT_FILE).exists());
}

#[test]
fn a_revival_queued_before_a_revision_or_lacking_a_record_fails_and_writes_nothing() {
    let db = Db::new("hook_revival_stale");
    let scratch = Scratch::new("hook-revival-stale");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [t]) = tasks(&db, ["stale"]);
    let first = contracted_in(&db, &cas, mission, t, "stale");
    db.store.task_delivered(t, 1).expect("delivered");
    let session = session_of(&db, t);

    let queued = under_held_contract(&db.store, &session, resume(LOST)).expect("bound");
    let queued = claimed_with(&db, RECOVERER, "recover-queued", &session, &queued);
    let latest = revised(&db, &first);
    let workspace = mounted(&scratch, "agent_worker_stale");
    let stale = hook
        .before_launch(&queued, &workspace)
        .expect_err("queued under revision 1");
    assert!(stale.contains("another contract"), "{stale}");
    assert!(!workspace.join(CONTRACT_FILE).exists(), "nothing written");
    // Its retry, rendered now, starts under revision 2.
    let retried = under_held_contract(&db.store, &session, resume(LOST)).expect("bound");
    let retried = claimed_with(&db, RECOVERER, "recover-queued-retry", &session, &retried);
    hook.before_launch(&retried, &workspace)
        .expect("rendered under the latest");
    assert_eq!(contract_in(&workspace), latest.digest);

    // A store lacking the records fails the revival, and writes nothing.
    let empty = Scratch::new("hook-revival-empty");
    store(&empty);
    let lacking = context_start_hook(db.store.clone(), empty.0.join("cas"), TRUSTED);
    let bare = mounted(&scratch, "agent_worker_bare");
    let missing = lacking
        .before_launch(&retried, &bare)
        .expect_err("a record is missing");
    assert!(missing.contains("does not hold"), "{missing}");
    assert!(!bare.join(CONTRACT_FILE).exists(), "nothing written");
}

#[test]
fn a_delivery_typed_into_a_live_worker_is_held_to_its_contract_when_it_is_typed() {
    let db = Db::new("hook_input");
    let scratch = Scratch::new("hook-input");
    let cas = store(&scratch);
    let hook = context_start_hook(db.store.clone(), scratch.0.join("cas"), TRUSTED);
    let (mission, [t, plain]) = tasks(&db, ["typed", "plain"]);
    let first = contracted_in(&db, &cas, mission, t, "typed");
    let session = "session_worker_hook";

    let live = mounted(&scratch, "agent_worker_live");
    let typed = claimed_with(
        &db,
        DISPATCHER,
        &format!("deliver-{t}-0"),
        session,
        &input(&bound(t, &first)),
    );
    hook.before_input(&typed, &live)
        .expect("typed under its contract");
    assert_eq!(contract_in(&live), first.digest);

    // Queued under revision 1, typed after revision 2 came: refused.
    let queued = claimed_with(
        &db,
        DISPATCHER,
        &format!("deliver-{t}-0-retry-1"),
        session,
        &input(&bound(t, &first)),
    );
    let latest = revised(&db, &first);
    let waiting = mounted(&scratch, "agent_worker_waiting");
    let stale = hook
        .before_input(&queued, &waiting)
        .expect_err("rendered under revision 1");
    assert!(stale.contains("another contract"), "{stale}");
    assert!(!waiting.join(CONTRACT_FILE).exists(), "nothing written");
    let retried = claimed_with(
        &db,
        DISPATCHER,
        &format!("deliver-{t}-0-retry-2"),
        session,
        &input(&bound(t, &latest)),
    );
    hook.before_input(&retried, &waiting)
        .expect("rendered under the latest");
    assert_eq!(contract_in(&waiting), latest.digest);

    // A brief-only delivery, a nudge and another login's text need nothing.
    let untouched = mounted(&scratch, "agent_worker_untouched");
    for (principal, key) in [
        (DISPATCHER, format!("deliver-{plain}-0")),
        (RECOVERER, "recover-nudge".to_string()),
        ("human", format!("deliver-{t}-0")),
    ] {
        let claim = claimed_with(&db, principal, &key, session, &input("continue"));
        hook.before_input(&claim, &untouched)
            .expect("nothing to check");
        assert!(!untouched.join(CONTRACT_FILE).exists(), "{principal} {key}");
    }
}
