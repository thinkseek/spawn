#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::{BUSY, Counted, READY};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::Outcome;
use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{BranchName, ExecutionId, TerminalName};
use crate::memory::MemoryStore;
use crate::port::{EventLog, WorkspaceStore};
use crate::time::{ManualClock, Timestamp};

#[test]
fn a_reclaimed_start_launches_and_types_only_once() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "only once", BUSY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let config = BridgeConfig::new("tester");
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config.clone(),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || store.launches().len() == 1);
    assert!(bridge.prompting.contains_key(&id));
    assert_eq!(store.launches().len(), 1);
    assert_eq!(command_outcome(&store, id), None);
    drop(bridge);

    store.expire_leases();
    store.set_pane(&terminal, READY);
    let mut reclaimed = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    reclaimed.recover().expect("recover");
    drive_work(&mut reclaimed, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert_eq!(store.launches().len(), 1, "no second terminal");
    let typed = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read")
        .into_iter()
        .filter(|record| {
            matches!(
                record.event.kind,
                EventKind::CommandStepped {
                    command_id,
                    step: CommandStep::Typed,
                    ..
                } if command_id == id
            )
        })
        .count();
    assert_eq!(typed, 1, "no second prompt");
}

#[test]
fn a_resumable_prompt_with_unknown_typing_retains_may_have_typed() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "uncertain", READY);
    store.fail_next_submit();
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    let Some(Outcome::Failed(error)) = command_outcome(&store, id) else {
        panic!("the uncertain typing failed")
    };
    assert!(error.contains(super::MAY_HAVE_TYPED), "{error}");
    assert!(!bridge.prompting.contains_key(&id));
}

#[test]
fn a_blocked_mount_does_not_hold_another_sessions_start() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let a = submit_resumable_start(&store, 1, "", READY);
    let b = submit_resumable_start(&store, 2, "", READY);
    let a_branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(a_branch.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);
    // One pass claims both starts and gives each its mount worker; then
    // wait on the workers, not on time: A's is at its gate, B's done.
    bridge.work().expect("work");
    mounts.wait_for("A held at the gate, B mounted", |mounts| {
        mounts.calls.load(Ordering::SeqCst) == 2
            && mounts.active.load(Ordering::SeqCst) == 1
            && mounts.completed.load(Ordering::SeqCst) == 1
    });
    drive_work(&mut bridge, &store, || command_outcome(&store, b).is_some());
    assert_eq!(command_outcome(&store, b), Some(Outcome::Succeeded));
    assert_eq!(command_outcome(&store, a), None);
    assert_eq!(mounts.calls.load(Ordering::SeqCst), 2);
    assert_eq!(mounts.active.load(Ordering::SeqCst), 1);
    mounts.release(&a_branch);
    mounts.wait_for("A mounted once released", |mounts| {
        mounts.completed.load(Ordering::SeqCst) == 2
    });
    drive_work(&mut bridge, &store, || command_outcome(&store, a).is_some());
    assert_eq!(command_outcome(&store, a), Some(Outcome::Succeeded));
}

#[test]
fn concurrent_mount_workers_are_bounded_to_eight() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let mut ids = Vec::new();
    for number in 1..=16 {
        let id = submit_resumable_start(&store, number, "", READY);
        ids.push(id);
        mounts.hold(BranchName::for_agent(&resumable_agent(number)));
    }
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 64;
    config.max_concurrent_mounts = 8;
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 8
    });
    assert_eq!(mounts.active.load(Ordering::SeqCst), 8);
    assert_eq!(mounts.peak.load(Ordering::SeqCst), 8);
    mounts.release_all();
    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });
    assert_eq!(mounts.peak.load(Ordering::SeqCst), 8);
    assert!(
        ids.iter()
            .all(|id| { command_outcome(&store, *id) == Some(Outcome::Succeeded) })
    );
}

#[test]
fn a_reclaimed_mounted_step_reuses_its_workspace() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    store.ensure_branch(&branch, None).expect("branch");
    let workspace = store.mount(&branch).expect("mount");
    store
        .append(NewEvent {
            agent_id: resumable_agent(1),
            session_id: resumable_session(1),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("{id}:mounted")),
            kind: EventKind::CommandStepped {
                command_id: id,
                step: CommandStep::Mounted,
                workspace: Some(workspace.clone()),
            },
        })
        .expect("the crash state's mounted record");
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    bridge.recover().expect("recover");
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        0,
        "recovery kept the unfinished start's mount"
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let records = store.read_global(GlobalPosition(0), 1_000).expect("read");
    let started = records.iter().find_map(|record| match &record.event.kind {
        EventKind::ExecutionStarted {
            workspace: started, ..
        } => Some(started),
        _ => None,
    });
    assert_eq!(started, Some(&workspace));
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| call.starts_with("mount "))
            .count(),
        1,
        "no remount"
    );
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        0
    );
}

#[test]
fn dropping_a_bridge_joins_an_in_flight_mount() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let _id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 1
    });
    assert_eq!(bridge.mounting.len(), 1);
    mounts.release(&branch);
    drop(bridge);
    assert_eq!(mounts.completed.load(Ordering::SeqCst), 1);
    assert_eq!(mounts.active.load(Ordering::SeqCst), 0);
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        1,
        "the unrecorded mount was released after its worker joined"
    );
}

#[test]
fn thirty_two_delayed_starts_complete_without_blocking_sleeps() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Counted::over(store.clone());
    let mut ids = Vec::new();
    for number in 1..=32 {
        let id = submit_resumable_start(&store, number, "work", READY);
        host.delay_next(TerminalName::for_execution(&ExecutionId::for_command(id)));
        ids.push(id);
    }
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 64;
    config.ready_attempts = 4;
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });
    assert!(
        ids.iter()
            .all(|id| { command_outcome(&store, *id) == Some(Outcome::Succeeded) })
    );
    assert_eq!(store.launches().len(), 32);
    assert!(
        host.captures() >= 64,
        "each engine was unready once and ready on a later claim: {}",
        host.captures()
    );
    assert!(bridge.prompting.is_empty());
    assert!(bridge.mounting.is_empty());
}
