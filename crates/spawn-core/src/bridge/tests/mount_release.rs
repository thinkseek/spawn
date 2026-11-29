#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::READY;
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig, mounted_key};
use crate::command::Outcome;
use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{BranchName, CommandId, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, WorkspaceStore};
use crate::time::{ManualClock, Timestamp};

struct FailReleaseLog {
    inner: Arc<MemoryStore>,
    fail_release: AtomicBool,
}

impl FailReleaseLog {
    fn new(inner: Arc<MemoryStore>) -> Self {
        Self {
            inner,
            fail_release: AtomicBool::new(false),
        }
    }

    fn fail_release(&self, fail: bool) {
        self.fail_release.store(fail, Ordering::SeqCst);
    }
}

impl EventLog for FailReleaseLog {
    fn append(&self, event: NewEvent) -> Result<crate::event::Appended, crate::port::StoreError> {
        if self.fail_release.load(Ordering::SeqCst)
            && matches!(
                event.kind,
                EventKind::CommandStepped {
                    step: CommandStep::MountReleased,
                    ..
                }
            )
        {
            return Err(crate::port::StoreError::Backend(
                "transient mount_released append failure".to_string(),
            ));
        }
        self.inner.append(event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<crate::event::EventRecord>, crate::port::StoreError> {
        self.inner.read_global(after, limit)
    }
}

fn unmount_calls(store: &MemoryStore) -> usize {
    store
        .workspace_calls()
        .iter()
        .filter(|call| *call == "unmount")
        .count()
}

fn has_command_step(
    records: &[crate::event::EventRecord],
    id: CommandId,
    target: CommandStep,
    workspace: &WorkspaceId,
) -> bool {
    records.iter().any(|record| {
        matches!(
            &record.event.kind,
            EventKind::CommandStepped {
                command_id,
                step,
                workspace: Some(ws),
            } if *command_id == id && *step == target && ws == workspace
        )
    })
}

#[test]
fn failed_mount_released_append_retries_and_remounts_unfinished_start_on_restart() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let log = Arc::new(FailReleaseLog::new(store.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        log.clone(),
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

    bridge.mounting.get_mut(&id).expect("mounting").cancel();
    mounts.fail_unmounts(true);
    mounts.release(&branch);
    while !bridge
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }
    bridge
        .poll()
        .expect("poll persists mounted after failed unmount");
    assert_eq!(bridge.abandoned_mounts.len(), 1);
    assert!(bridge.abandoned_mounts[0].recorded_generation.is_some());
    assert!(!bridge.abandoned_mounts[0].unmounted);
    let ws1 = bridge.abandoned_mounts[0].workspace.clone();
    assert!(mounts.is_mounted(&ws1));

    mounts.fail_unmounts(false);
    log.fail_release(true);
    bridge
        .poll()
        .expect("poll unmounts ws1 but retains entry after MountReleased failure");
    assert_eq!(unmount_calls(&store), 1);
    assert!(!mounts.is_mounted(&ws1));
    assert_eq!(bridge.abandoned_mounts.len(), 1);
    assert!(bridge.abandoned_mounts[0].unmounted);

    bridge
        .poll()
        .expect("second poll retries only MountReleased without re-unmounting");
    assert_eq!(unmount_calls(&store), 1);
    assert_eq!(bridge.abandoned_mounts.len(), 1);

    drop(bridge);
    assert!(!mounts.is_mounted(&ws1));

    log.fail_release(false);
    let mut restarted = Bridge::new(
        log,
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    restarted.recover().expect("recover");
    store.expire_leases();
    drive_work(&mut restarted, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));

    let records = store.read_global(GlobalPosition(0), 1_000).expect("read");
    let started_ws = records
        .iter()
        .find_map(|record| match &record.event.kind {
            EventKind::ExecutionStarted {
                command_id,
                workspace,
                ..
            } if *command_id == id => Some(workspace.clone()),
            _ => None,
        })
        .expect("execution started");
    assert_ne!(started_ws, ws1, "reclaimed start remounted fresh workspace");
    assert!(mounts.is_mounted(&started_ws));
    assert_eq!(mounts.calls.load(Ordering::SeqCst), 2);
    assert!(has_command_step(
        &records,
        id,
        CommandStep::MountReleased,
        &ws1
    ));
    assert!(has_command_step(
        &records,
        id,
        CommandStep::Mounted,
        &started_ws
    ));
}

#[test]
fn failed_mount_released_append_recovers_on_next_poll_without_remounting_or_reunmounting() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let log = Arc::new(FailReleaseLog::new(store.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge = Bridge::new(
        log.clone(),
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
    bridge.work().expect("work retains failed unmount");
    let ws1 = bridge.abandoned_mounts[0].workspace.clone();

    mounts.fail_unmounts(false);
    log.fail_release(true);
    bridge
        .poll()
        .expect("poll unmounts but retains failed append");
    assert_eq!(bridge.abandoned_mounts.len(), 1);
    assert!(bridge.abandoned_mounts[0].unmounted);
    assert_eq!(unmount_calls(&store), 1);

    log.fail_release(false);
    bridge.poll().expect("poll retries MountReleased append");
    assert!(bridge.abandoned_mounts.is_empty());
    assert_eq!(unmount_calls(&store), 1);
    let records = store.read_global(GlobalPosition(0), 1_000).expect("read");
    assert!(has_command_step(
        &records,
        id,
        CommandStep::MountReleased,
        &ws1
    ));
}

fn record_peer_mount(
    store: &MemoryStore,
    number: u64,
    command_id: CommandId,
    workspace: &WorkspaceId,
) {
    store
        .append(NewEvent {
            agent_id: resumable_agent(number),
            session_id: resumable_session(number),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(mounted_key(command_id, 1)),
            kind: EventKind::CommandStepped {
                command_id,
                step: CommandStep::Mounted,
                workspace: Some(workspace.clone()),
            },
        })
        .expect("peer mounted");
}

#[test]
fn reaping_duplicate_same_id_mount_does_not_unmount_reused_workspace() {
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

    let ws1 = store.mount(&branch).expect("peer mount");
    record_peer_mount(&store, 1, id, &ws1);
    store.expire_leases();
    bridge.work().expect("work cancels duplicate worker");
    assert_eq!(command_outcome(&store, id), None);
    let pending = bridge.mounting.get(&id).expect("still mounting");
    assert!(pending.cancelled);
    assert!(pending.cancel.load(Ordering::SeqCst));

    mounts.preset_mount(branch.clone(), ws1.clone());
    mounts.release(&branch);
    while !bridge
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }

    store.expire_leases();
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert_eq!(unmount_calls(&store), 0);
    assert!(mounts.is_mounted(&ws1));
    assert!(bridge.mounting.is_empty());
    assert!(bridge.abandoned_mounts.is_empty());
}

#[test]
fn delayed_duplicate_same_id_mount_does_not_unmount_active_execution_on_poll_or_drop() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store1 = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts1 = Arc::new(GatedMounts::new(store1.clone()));
    let id1 = submit_resumable_start(&store1, 1, "", READY);
    let branch1 = BranchName::for_agent(&resumable_agent(1));
    mounts1.hold(branch1.clone());
    let mut bridge1 = Bridge::new(
        store1.clone(),
        store1.clone(),
        mounts1.clone(),
        store1.clone(),
        BridgeConfig::new("bridge-1"),
    )
    .with_clock(clock.clone());
    let _release1 = ReleaseMounts(&mounts1);
    drive_work(&mut bridge1, &store1, || {
        mounts1.calls.load(Ordering::SeqCst) == 1
    });

    let ws1 = store1.mount(&branch1).expect("peer mount 1");
    record_peer_mount(&store1, 1, id1, &ws1);
    store1.expire_leases();
    let mut bridge_peer = Bridge::new(
        store1.clone(),
        store1.clone(),
        mounts1.clone(),
        store1.clone(),
        BridgeConfig::new("bridge-peer"),
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge_peer, &store1, || {
        command_outcome(&store1, id1).is_some()
    });
    assert_eq!(command_outcome(&store1, id1), Some(Outcome::Succeeded));

    mounts1.preset_mount(branch1.clone(), ws1.clone());
    mounts1.release(&branch1);
    while !bridge1
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }
    bridge1.work().expect("work reaps delayed duplicate");
    bridge1.poll().expect("poll reaps delayed worker");
    assert_eq!(unmount_calls(&store1), 0);
    assert!(mounts1.is_mounted(&ws1));
    assert!(bridge1.mounting.is_empty());
    assert!(bridge1.abandoned_mounts.is_empty());

    let store2 = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts2 = Arc::new(GatedMounts::new(store2.clone()));
    let id2 = submit_resumable_start(&store2, 2, "", READY);
    let branch2 = BranchName::for_agent(&resumable_agent(2));
    mounts2.hold(branch2.clone());
    let mut bridge2 = Bridge::new(
        store2.clone(),
        store2.clone(),
        mounts2.clone(),
        store2.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock);
    let _release2 = ReleaseMounts(&mounts2);
    drive_work(&mut bridge2, &store2, || {
        mounts2.calls.load(Ordering::SeqCst) == 1
    });

    let ws2 = store2.mount(&branch2).expect("peer mount 2");
    record_peer_mount(&store2, 2, id2, &ws2);
    let ws2_alias = WorkspaceId::new("2:/symlink/workspaces/2").expect("alias");
    mounts2.canonical_alias(ws2_alias.clone(), ws2.clone());
    mounts2.preset_mount(branch2.clone(), ws2_alias);
    mounts2.release(&branch2);
    drop(bridge2);
    assert_eq!(unmount_calls(&store2), 0);
    assert!(mounts2.is_mounted(&ws2));
}

#[test]
fn late_mount_when_cancel_refuses_without_failing_command_when_peer_mounted() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    mounts.check_ready_after_gate(true);
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge_a = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("bridge-a"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge_a, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 1
    });

    let ws1 = store.mount(&branch).expect("peer mount");
    record_peer_mount(&store, 1, id, &ws1);
    mounts.release(&branch);
    while !bridge_a
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }

    store.expire_leases();
    drive_work(&mut bridge_a, &store, || {
        command_outcome(&store, id).is_some()
    });
    let inner_mounts = store
        .workspace_calls()
        .iter()
        .filter(|call| call.starts_with("mount "))
        .count();
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert_eq!(inner_mounts, 1);
    assert_eq!(unmount_calls(&store), 0);
    assert!(mounts.is_mounted(&ws1));
    assert!(bridge_a.mounting.is_empty());
}

#[test]
fn abandoned_unmount_rechecks_log_under_lock_and_spares_peer_workspace() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let id = submit_resumable_start(&store, 1, "", READY);
    let branch = BranchName::for_agent(&resumable_agent(1));
    mounts.hold(branch.clone());
    let mut bridge_a = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        BridgeConfig::new("bridge-a"),
    )
    .with_clock(clock);
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge_a, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 1
    });

    let ws1 = store.mount(&branch).expect("peer mount");
    mounts.preset_mount(branch.clone(), ws1.clone());
    let store_hook = Arc::clone(&store);
    let ws_hook = ws1.clone();
    mounts.on_unmount_before_ready(move || {
        record_peer_mount(&store_hook, 1, id, &ws_hook);
    });
    mounts.release(&branch);
    while !bridge_a
        .mounting
        .values()
        .all(|pending| pending.handle.is_finished())
    {
        std::thread::yield_now();
    }

    drop(bridge_a);
    assert_eq!(unmount_calls(&store), 0);
    assert!(mounts.is_mounted(&ws1));
}
