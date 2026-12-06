//! #381 regression for the startup orphan-mount sweep
//! ([`Bridge::release_orphan_mounts`](crate::bridge::Bridge::release_orphan_mounts),
//! `crates/spawn-core/src/bridge/recovery.rs`): a `CommandStep::Mounted`
//! record whose command has no open execution and no unfinished lease is an
//! orphan left by a crash between mount and `execution.started`; `recover()`
//! must unmount it and record `MountReleased`. An unmount that fails is
//! fail-soft for that orphan (left for the next restart, no release record),
//! and a later recovery sweeps it once the unmount succeeds.

use std::sync::Arc;

use super::gated::GatedMounts;
use super::{Bridge, BridgeConfig};
use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{AgentId, BranchName, CommandId, SessionId};
use crate::memory::MemoryStore;
use crate::port::{EventLog, WorkspaceStore};
use crate::time::{ManualClock, Timestamp};

struct OrphanWorld {
    store: Arc<MemoryStore>,
    mounts: Arc<GatedMounts>,
    ws: crate::id::WorkspaceId,
    command: CommandId,
}

fn orphan_world(fail_unmount: bool) -> OrphanWorld {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    mounts.fail_unmounts(fail_unmount);
    let agent = AgentId::new("agent_orphan").expect("agent");
    let session = SessionId::new("session_orphan").expect("session");
    let command = CommandId(777);
    let branch = BranchName::for_agent(&agent);
    mounts
        .ensure_branch(&branch, None)
        .expect("the orphan branch exists");
    let ws = mounts
        .mount(&branch)
        .expect("the orphan workspace is mounted");
    // The mount the crashed Bridge recorded before it died.
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("cmd_{}:mounted:1", command.0)),
            kind: EventKind::CommandStepped {
                command_id: command,
                step: CommandStep::Mounted,
                workspace: Some(ws.clone()),
            },
        })
        .expect("append the recorded mount");
    OrphanWorld {
        store,
        mounts,
        ws,
        command,
    }
}

fn bridge_over(world: &OrphanWorld) -> Bridge {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    Bridge::new(
        world.store.clone(),
        world.store.clone(),
        world.mounts.clone(),
        world.store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock)
}

fn has_release(world: &OrphanWorld) -> bool {
    world
        .store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read log")
        .iter()
        .any(|record| {
            if let EventKind::CommandStepped {
                command_id,
                step: CommandStep::MountReleased,
                workspace: Some(ws),
                ..
            } = &record.event.kind
            {
                command_id == &world.command && ws == &world.ws
            } else {
                false
            }
        })
}

#[test]
fn recover_sweeps_a_recorded_orphan_mount_and_records_release() {
    let world = orphan_world(false);
    let mut bridge = bridge_over(&world);
    bridge.recover().expect("recovery runs the orphan sweep");
    assert!(
        !world.mounts.is_mounted(&world.ws),
        "the orphan mount is unmounted at recovery"
    );
    assert!(has_release(&world), "a MountReleased step is recorded");
}

#[test]
fn failed_orphan_unmount_is_left_for_the_next_recovery_then_swept() {
    let world = orphan_world(true);
    {
        let mut bridge = bridge_over(&world);
        bridge
            .recover()
            .expect("recovery stays ok when an orphan unmount fails");
    }
    assert!(
        world.mounts.is_mounted(&world.ws),
        "a failed unmount leaves the orphan mounted for a later restart"
    );
    assert!(
        !has_release(&world),
        "no MountReleased is recorded while unmount fails"
    );

    // The unmount fault clears; a fresh Bridge (a restart) recovers and sweeps.
    world.mounts.fail_unmounts(false);
    let mut restarted = bridge_over(&world);
    restarted
        .recover()
        .expect("the second recovery sweeps the orphan");
    assert!(
        !world.mounts.is_mounted(&world.ws),
        "the retry unmounts the orphan"
    );
    assert!(has_release(&world), "the retry records MountReleased");
}
