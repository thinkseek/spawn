#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::{BUSY, READY};
use super::rig::{
    command_outcome, drive_until, drive_work, resumable_agent, resumable_session,
    submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{BranchName, ExecutionId, IdempotencyKey, Principal, TerminalName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, TerminalHost};
use crate::screen::ScreenState;
use crate::time::{ManualClock, Timestamp};

#[test]
fn starts_pending_tracks_mounting_and_prompting_but_not_waiting_inputs() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    assert!(!bridge.starts_pending());

    let start_id = submit_resumable_start(&store, 1, "go", BUSY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 1
    });
    assert!(
        bridge.starts_pending(),
        "pending mount worker marks starts_pending"
    );

    mounts.release(&branch);
    drive_until(&mut bridge, &store, |bridge| !bridge.prompting.is_empty());
    assert!(bridge.mounting.is_empty());
    assert!(
        bridge.starts_pending(),
        "pending prompt readiness marks starts_pending"
    );

    let terminal = TerminalName::for_execution(&ExecutionId::for_command(start_id));
    store.set_pane(&terminal, READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, start_id).is_some()
    });
    assert_eq!(command_outcome(&store, start_id), Some(Outcome::Succeeded));
    assert!(
        !bridge.starts_pending(),
        "finished start clears starts_pending"
    );

    store.set_pane(&terminal, BUSY);
    let input_id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new("waiting-input").expect("key"),
                action: CommandAction::Input {
                    text: "still busy".to_string(),
                    tags: Vec::new(),
                },
            },
        )
        .expect("submit input");
    bridge.work().expect("work holds waiting input");
    assert!(bridge.held.contains_key(&input_id));
    assert!(
        !bridge.starts_pending(),
        "waiting Input is not a pending start"
    );
    assert!(!bridge.ends_pending(), "waiting Input is not a pending end");
}

#[test]
fn another_bridges_finish_clears_held_and_reaps_cancelled_mount_without_new_starts() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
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
    assert!(bridge.held.contains_key(&id));
    assert!(bridge.starts_pending());
    assert_eq!(bridge.mounting.len(), 1);

    let claimed = store
        .claim("other", Duration::from_mins(1))
        .expect("claim")
        .expect("claimed");
    assert_eq!(claimed.command_id, id);
    store
        .finish(
            &claimed,
            &Outcome::Failed("cancelled elsewhere".to_string()),
        )
        .expect("finish");

    bridge.catch_up().expect("catch_up");
    assert!(
        !bridge.held.contains_key(&id),
        "fold_finished_command clears held"
    );
    assert!(
        !bridge.starts_pending(),
        "cancelled mount no longer counts as pending start"
    );
    assert!(
        bridge
            .mounting
            .get(&id)
            .is_some_and(|pending| pending.cancelled)
    );

    mounts.release(&branch);
    while !bridge
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }
    bridge.work().expect("work reaps without new starts");
    assert!(
        bridge.mounting.is_empty(),
        "work reaped cancelled mount without new starts"
    );
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        1
    );
}

#[test]
fn follow_screen_does_not_record_ready_while_start_is_prompting() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "delayed prompt", BUSY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(id));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    drive_until(&mut bridge, &store, |bridge| !bridge.prompting.is_empty());

    store.set_pane(&terminal, READY);
    bridge.poll().expect("first poll while prompting");
    bridge.poll().expect("second poll while prompting");
    let ready_before_typing = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read")
        .into_iter()
        .filter(|record| {
            matches!(
                record.event.kind,
                EventKind::ScreenObserved {
                    state: ScreenState::Ready,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        ready_before_typing, 0,
        "follow_screen did not record Ready while type_prompt was still pending"
    );

    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let pane = store
        .capture_tail(
            &terminal,
            &WorkspaceId::new("1:/workspaces/1").expect("workspace"),
            super::TAIL_LINES,
        )
        .expect("pane");
    assert!(pane.contains("delayed prompt"), "{pane}");
}

#[test]
fn failed_cancelled_mount_unmount_retries_and_records_release() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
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

    let claimed = store
        .claim("other", Duration::from_mins(1))
        .expect("claim")
        .expect("claimed");
    store
        .finish(&claimed, &Outcome::Failed("cancelled".to_string()))
        .expect("finish");

    mounts.fail_unmounts(true);
    mounts.release(&branch);
    while !bridge
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }
    let (work_report, _) = bridge.work().expect("work reaps failed unmount");
    assert!(
        work_report
            .notes
            .iter()
            .any(|note| note.contains("transient unmount failure")),
        "{:?}",
        work_report.notes
    );
    assert!(bridge.mounting.is_empty());
    assert_eq!(bridge.abandoned_mounts.len(), 1);
    assert!(bridge.abandoned_mounts[0].recorded_generation.is_some());
    assert!(
        store
            .read_global(GlobalPosition(0), 1_000)
            .expect("read")
            .iter()
            .any(|record| matches!(
                record.event.kind,
                EventKind::CommandStepped {
                    command_id,
                    step: CommandStep::Mounted,
                    ..
                } if command_id == id
            ))
    );

    mounts.fail_unmounts(false);
    bridge.poll().expect("poll retries failed unmount");
    assert!(bridge.abandoned_mounts.is_empty());
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        1
    );
    assert!(
        store
            .read_global(GlobalPosition(0), 1_000)
            .expect("read")
            .iter()
            .any(|record| matches!(
                record.event.kind,
                EventKind::CommandStepped {
                    command_id,
                    step: CommandStep::MountReleased,
                    ..
                } if command_id == id
            ))
    );
}

#[test]
fn failed_drop_mount_unmount_is_recovered_on_restart() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 1
    });

    let claimed = store
        .claim("other", Duration::from_mins(1))
        .expect("claim")
        .expect("claimed");
    store
        .finish(&claimed, &Outcome::Failed("cancelled".to_string()))
        .expect("finish");

    mounts.fail_unmounts(true);
    mounts.release(&branch);
    drop(bridge);
    assert_eq!(mounts.completed.load(Ordering::SeqCst), 1);
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        0
    );

    mounts.fail_unmounts(false);
    let mut restarted = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    restarted.recover().expect("recover");
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        1
    );
    assert!(
        store
            .read_global(GlobalPosition(0), 1_000)
            .expect("read")
            .iter()
            .any(|record| matches!(
                record.event.kind,
                EventKind::CommandStepped {
                    command_id,
                    step: CommandStep::MountReleased,
                    ..
                } if command_id == id
            ))
    );
}

#[test]
fn cancelled_mount_does_not_release_another_bridges_recorded_mount() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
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

    let claimed = store
        .claim("other", Duration::from_mins(1))
        .expect("claim")
        .expect("claimed");
    let peer_workspace = WorkspaceId::new("99:/workspaces/peer").expect("ws");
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
                workspace: Some(peer_workspace.clone()),
            },
        })
        .expect("peer recorded mounted");
    store
        .finish(&claimed, &Outcome::Failed("cancelled".to_string()))
        .expect("finish");

    mounts.fail_unmounts(true);
    mounts.release(&branch);
    while !bridge
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }
    bridge.work().expect("work reaps failed unmount");
    assert_eq!(bridge.abandoned_mounts.len(), 1);
    assert!(
        bridge.abandoned_mounts[0].recorded_generation.is_none(),
        "did not claim ownership of peer Bridge's mounted step"
    );

    mounts.fail_unmounts(false);
    bridge.poll().expect("poll retries unmount");
    assert!(bridge.abandoned_mounts.is_empty());
    assert_eq!(
        store
            .workspace_calls()
            .iter()
            .filter(|call| *call == "unmount")
            .count(),
        1
    );
    assert!(
        !store
            .read_global(GlobalPosition(0), 1_000)
            .expect("read")
            .iter()
            .any(|record| matches!(
                record.event.kind,
                EventKind::CommandStepped {
                    command_id,
                    step: CommandStep::MountReleased,
                    ..
                } if command_id == id
            )),
        "peer Bridge's mounted step must not be marked released"
    );
    assert_ne!(peer_workspace.as_str(), "1:/workspaces/1");
}
