#![cfg(test)]

//! The engine check (`record_engine_check`): the executions a Bridge saw
//! running, what a reader of the fleet trusts a running record by. None
//! before the Bridge took its name and looked up every runner; none from a
//! pass that could not look a runner up; never an execution being ended.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::fakes::RecordedQueue;
use super::rig::World;
use super::{Bridge, BridgeConfig};
use crate::bridge::config::ENGINE_CHECK_RECORD_MS;
use crate::command::{CommandAction, Submission};
use crate::event::EventKind;
use crate::event::GlobalPosition;
use crate::id::{CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, Runner, TerminalHost};
use crate::time::{ManualClock, Timestamp};

fn execution() -> ExecutionId {
    ExecutionId::for_command(CommandId(1))
}

/// The checks the World's Bridge (`tester`) recorded since it took its name.
fn checks(world: &World) -> Vec<Vec<ExecutionId>> {
    world.store.engine_checks("tester")
}

fn ended(world: &World) -> bool {
    world
        .store
        .read_global(GlobalPosition(0), 10_000)
        .expect("read")
        .iter()
        .any(|record| matches!(record.event.kind, EventKind::ExecutionEnded { .. }))
}

#[test]
fn a_restarted_bridge_vouches_for_an_engine_only_after_its_first_pass_looked() {
    let mut world = World::new();
    // The loop restarts: the new Bridge takes the name and replays the log.
    world.restart();
    assert!(checks(&world).is_empty(), "nothing at recovery");
    world.tick();
    assert_eq!(
        checks(&world),
        [vec![execution()]],
        "its first pass saw it run"
    );
    // Nothing changed within the interval: no second record.
    world.tick();
    assert_eq!(checks(&world).len(), 1);
    world.advance(u64::try_from(ENGINE_CHECK_RECORD_MS).expect("ms"));
    world.tick();
    assert_eq!(checks(&world).len(), 2, "renewed once per interval");
}

#[test]
fn a_pass_that_could_not_look_a_runner_up_vouches_for_nothing() {
    let mut world = World::new();
    world.restart();
    world.terminal.runner_fails.store(true, Ordering::SeqCst);
    let warnings = world.tick();
    assert!(checks(&world).is_empty(), "no check from a failed lookup");
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("no engine check is recorded")),
        "{warnings:?}"
    );
    // An earlier check is not renewed either.
    world.terminal.runner_fails.store(false, Ordering::SeqCst);
    world.tick();
    assert_eq!(checks(&world), [vec![execution()]]);
    world.advance(u64::try_from(ENGINE_CHECK_RECORD_MS).expect("ms"));
    world.terminal.runner_fails.store(true, Ordering::SeqCst);
    world.tick();
    assert_eq!(checks(&world).len(), 1, "a failed lookup renews nothing");
}

#[test]
fn a_pass_whose_fleet_lookup_failed_once_vouches_for_nothing() {
    // PR #352 round 3 review: the fleet's one call failed, each terminal
    // answered when asked again, and the pass published its check.
    let mut world = World::new();
    world.restart();
    world.terminal.runner_failures.store(1, Ordering::SeqCst);
    world.tick();
    assert!(
        checks(&world).is_empty(),
        "no check from a pass with a failed lookup"
    );
    world.tick();
    assert_eq!(checks(&world), [vec![execution()]]);
    // Nor is one renewed by such a pass.
    world.advance(u64::try_from(ENGINE_CHECK_RECORD_MS).expect("ms"));
    world.terminal.runner_failures.store(1, Ordering::SeqCst);
    world.tick();
    assert_eq!(
        checks(&world).len(),
        1,
        "a transient failure renews nothing"
    );
}

#[test]
fn a_pass_whose_advance_lookup_failed_once_vouches_for_nothing() {
    // PR #352 round 3 review: with no watch each execution asks its own
    // terminal as it is advanced; that lookup failed, the check's own one
    // succeeded, and the pass renewed its check.
    let mut world = World::new();
    world.restart();
    world.bridge.config.watch = None;
    world.tick();
    assert_eq!(checks(&world), [vec![execution()]]);
    world.advance(u64::try_from(ENGINE_CHECK_RECORD_MS).expect("ms"));
    world.terminal.runner_failures.store(1, Ordering::SeqCst);
    world.tick();
    assert_eq!(
        checks(&world).len(),
        1,
        "the advance's failed lookup renews nothing"
    );
    world.tick();
    assert_eq!(checks(&world).len(), 2, "the next whole pass renews it");
}

#[test]
fn a_gone_engine_whose_final_checkpoint_fails_is_in_no_check() {
    let mut world = World::new();
    world.restart();
    // While no Bridge ran, the engine died and the workspace's commits fail:
    // the Bridge knows it gone on its first pass, and its end cannot finish.
    let terminal = TerminalName::for_execution(&execution());
    let workspace = world
        .bridge
        .sessions
        .get(&SessionId::new("session_one").expect("session"))
        .and_then(|view| view.active.as_ref())
        .map(|active| active.workspace.clone())
        .expect("its workspace");
    world.engine_writes("{\"type\":\"user\"}\n");
    world.store.fail_commits(true);
    TerminalHost::terminate(&*world.store, &terminal, &workspace).expect("kill");
    world.tick();
    assert!(!ended(&world), "its end waits on the final checkpoint");
    assert_eq!(
        checks(&world),
        [Vec::<ExecutionId>::new()],
        "not vouched for"
    );
}

#[test]
fn an_engine_its_bridge_is_ending_is_in_no_check_while_it_still_runs() {
    let mut world = World::new();
    world.restart();
    world.tick();
    assert_eq!(checks(&world), [vec![execution()]]);
    // A person stops it and its engine will not die: the end waits with
    // the engine still running. The Bridge is ending it: it vouches for no
    // engine it is ending, and nothing typed would reach it.
    world.terminal.kill_fails.store(true, Ordering::SeqCst);
    world
        .store
        .submit(
            &Principal::new("human").expect("principal"),
            &Submission {
                agent_id: World::agent(),
                session_id: SessionId::new("session_one").expect("session"),
                idempotency_key: IdempotencyKey::new("stop-1").expect("key"),
                action: CommandAction::Stop {},
            },
        )
        .expect("submit stop");
    world.tick();
    world.tick();
    assert!(!ended(&world), "its end waits on the kill");
    let terminal = TerminalName::for_execution(&execution());
    let workspace = world
        .bridge
        .sessions
        .get(&SessionId::new("session_one").expect("session"))
        .and_then(|view| view.active.as_ref())
        .map(|active| active.workspace.clone())
        .expect("its workspace");
    assert!(
        matches!(
            TerminalHost::runner(&*world.store, &terminal, &workspace),
            Ok(Runner::Running)
        ),
        "the engine still runs"
    );
    assert_eq!(
        checks(&world).last(),
        Some(&Vec::<ExecutionId>::new()),
        "not vouched for: {:?}",
        checks(&world)
    );
}

#[test]
fn a_bridge_that_owns_no_name_records_no_engine_check() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        queue,
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());
    bridge.poll().expect("poll");
    clock.advance(Duration::from_mins(1));
    bridge.poll().expect("poll");
    assert!(store.engine_checks("tester").is_empty());
}
