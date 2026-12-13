#![cfg(test)]

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::{BUSY, Counted, READY};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::{Claimed, CommandAction, Outcome, Submission};
use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{
    BranchName, CommandId, ExecutionId, IdempotencyKey, Principal, TerminalName, WorkspaceId,
};
use crate::memory::{MemoryStore, MemoryWatch};
use crate::port::{CommandQueue, EventLog, StartWorkspaceHook, WorkspaceStore};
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

/// What a start hook saw when it ran: the command, the directory it was
/// given, whether that workspace was mounted then and how many terminals
/// had been launched.
type HookCall = (CommandId, PathBuf, bool, usize);

/// A workspace hook that notes each call, before a launch and before an
/// input alike, and answers what `answer` does for its command.
struct NotingHook {
    store: Arc<MemoryStore>,
    answer: fn(&Claimed) -> Result<(), String>,
    calls: Mutex<Vec<HookCall>>,
}

impl NotingHook {
    fn note(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        let mounted = workspace
            .file_name()
            .and_then(|number| {
                WorkspaceId::new(format!(
                    "{}:{}",
                    number.to_string_lossy(),
                    workspace.display()
                ))
                .ok()
            })
            .is_some_and(|id| self.store.is_mounted(&id));
        self.calls.lock().expect("calls").push((
            claimed.command_id,
            workspace.to_path_buf(),
            mounted,
            self.store.launches().len(),
        ));
        (self.answer)(claimed)
    }
}

impl StartWorkspaceHook for NotingHook {
    fn before_launch(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        self.note(claimed, workspace)
    }

    fn before_input(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        self.note(claimed, workspace)
    }
}

/// A Bridge over `store` with `hook` run before each launch.
fn hooked(store: &Arc<MemoryStore>, clock: Arc<ManualClock>, hook: Arc<NotingHook>) -> Bridge {
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock)
    .with_start_workspace_hook(hook)
}

#[test]
fn a_start_hook_runs_in_the_mounted_workspace_before_the_launch() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "hooked", READY);
    let hook = Arc::new(NotingHook {
        store: store.clone(),
        answer: |_| Ok(()),
        calls: Mutex::default(),
    });
    let mut bridge = hooked(&store, clock, hook.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    assert_eq!(store.launches().len(), 1);
    let calls = hook.calls.lock().expect("calls").clone();
    assert_eq!(
        calls,
        [(id, PathBuf::from("/workspaces/1"), true, 0)],
        "once, in the mounted workspace, before any terminal"
    );
}

#[test]
fn a_failed_start_hook_gives_the_mount_up_fails_the_start_and_launches_nothing() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "held", READY);
    let hook = Arc::new(NotingHook {
        store: store.clone(),
        answer: |_| Err("the context is not written".to_string()),
        calls: Mutex::default(),
    });
    let mut bridge = hooked(&store, clock, hook.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(
        command_outcome(&store, id),
        Some(Outcome::Failed("the context is not written".to_string()))
    );
    assert!(store.launches().is_empty(), "no terminal");
    let workspace = WorkspaceId::new("1:/workspaces/1").expect("a workspace");
    assert!(!store.is_mounted(&workspace), "the mount is given up");
    let started = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read")
        .into_iter()
        .any(|record| matches!(record.event.kind, EventKind::ExecutionStarted { .. }));
    assert!(!started, "no execution recorded");
    assert_eq!(hook.calls.lock().expect("calls").len(), 1);
}

/// A Bridge over `store` that follows its engines' runners, with `hook`
/// run before each launch, as a resume needs.
fn watched_hooked(
    store: &Arc<MemoryStore>,
    clock: Arc<ManualClock>,
    hook: Arc<NotingHook>,
) -> Bridge {
    let mut config = BridgeConfig::new("tester");
    config.watch = Some(Arc::new(MemoryWatch::new()));
    config.ready_interval = std::time::Duration::ZERO;
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock)
    .with_start_workspace_hook(hook)
}

/// Session `number`, started and then stopped under `bridge`, resumed:
/// the resume's command, its terminal ready for it.
fn stopped_then_resumed(bridge: &mut Bridge, store: &Arc<MemoryStore>, number: u64) -> CommandId {
    let start = submit_resumable_start(store, number, "", READY);
    drive_work(bridge, store, || command_outcome(store, start).is_some());
    assert_eq!(command_outcome(store, start), Some(Outcome::Succeeded));
    let human = Principal::new("human").expect("principal");
    let submitted = |key: &str, action: CommandAction| {
        store
            .submit(
                &human,
                &Submission {
                    agent_id: resumable_agent(number),
                    session_id: resumable_session(number),
                    idempotency_key: IdempotencyKey::new(key).expect("key"),
                    action,
                },
            )
            .expect("submitted")
    };
    let stop = submitted("stop-before-resume", CommandAction::Stop {});
    drive_work(bridge, store, || command_outcome(store, stop).is_some());
    bridge.poll().expect("poll after the stop");
    let resume = submitted(
        "resume",
        CommandAction::Resume {
            prompt: None,
            model: None,
        },
    );
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(resume)),
        READY,
    );
    resume
}

/// Refuses a resume, lets anything else through.
fn refuse_resume(claimed: &Claimed) -> Result<(), String> {
    if matches!(claimed.action(), Ok(CommandAction::Resume { .. })) {
        return Err("the resumed context is not written".to_string());
    }
    Ok(())
}

#[test]
fn a_resume_runs_the_start_hook_in_its_mounted_workspace_before_its_launch_or_fails() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let hook = Arc::new(NotingHook {
        store: store.clone(),
        answer: |_| Ok(()),
        calls: Mutex::default(),
    });
    let mut bridge = watched_hooked(&store, clock, hook.clone());
    let resume = stopped_then_resumed(&mut bridge, &store, 8);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, resume).is_some()
    });
    assert_eq!(command_outcome(&store, resume), Some(Outcome::Succeeded));
    assert_eq!(
        store.launches().len(),
        2,
        "the start's terminal and the resume's"
    );
    let calls = hook.calls.lock().expect("calls").clone();
    let [_, (command, _, mounted, launched)] = calls.as_slice() else {
        panic!("once for the start and once for the resume: {calls:?}");
    };
    assert_eq!(*command, resume);
    assert!(*mounted, "the resume's workspace is mounted when it runs");
    assert_eq!(*launched, 1, "before the resume's terminal");

    // A resume whose hook fails gives its mount up and launches nothing.
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let hook = Arc::new(NotingHook {
        store: store.clone(),
        answer: refuse_resume,
        calls: Mutex::default(),
    });
    let mut bridge = watched_hooked(&store, clock, hook.clone());
    let resume = stopped_then_resumed(&mut bridge, &store, 9);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, resume).is_some()
    });
    assert_eq!(
        command_outcome(&store, resume),
        Some(Outcome::Failed(
            "the resumed context is not written".to_string()
        ))
    );
    assert_eq!(store.launches().len(), 1, "the start's terminal only");
    let calls = hook.calls.lock().expect("calls").clone();
    let [_, (command, workspace, true, 1)] = calls.as_slice() else {
        panic!("the resume's hook ran mounted, before any launch of its own: {calls:?}");
    };
    assert_eq!(*command, resume);
    let number = workspace.file_name().expect("a mount").to_string_lossy();
    let id = WorkspaceId::new(format!("{number}:{}", workspace.display())).expect("an id");
    assert!(!store.is_mounted(&id), "the resume's mount is given up");
    let its_execution = ExecutionId::for_command(resume);
    let started = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read")
        .into_iter()
        .any(|record| {
            matches!(record.event.kind, EventKind::ExecutionStarted { .. })
                && record.event.execution_id.as_ref() == Some(&its_execution)
        });
    assert!(!started, "no execution recorded for the resume");
}

/// Refuses an input whose text is stale, lets anything else through.
fn refuse_stale_input(claimed: &Claimed) -> Result<(), String> {
    if matches!(claimed.action(), Ok(CommandAction::Input { text, .. }) if text.starts_with("stale"))
    {
        return Err("typed under an earlier contract".to_string());
    }
    Ok(())
}

/// How many times `command`'s text was typed.
fn typed(store: &Arc<MemoryStore>, command: CommandId) -> usize {
    store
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
                } if command_id == command
            )
        })
        .count()
}

#[test]
fn an_input_runs_the_hook_in_its_workspace_right_before_typing_and_a_refusal_types_nothing() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let hook = Arc::new(NotingHook {
        store: store.clone(),
        answer: refuse_stale_input,
        calls: Mutex::default(),
    });
    let mut bridge = watched_hooked(&store, clock, hook.clone());
    let start = submit_resumable_start(&store, 10, "", READY);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, start).is_some()
    });
    assert_eq!(command_outcome(&store, start), Some(Outcome::Succeeded));
    let input = |key: &str, text: &str| {
        store
            .submit(
                &Principal::new("spawn-dispatch").expect("principal"),
                &Submission {
                    agent_id: resumable_agent(10),
                    session_id: resumable_session(10),
                    idempotency_key: IdempotencyKey::new(key).expect("key"),
                    action: CommandAction::Input {
                        text: text.to_string(),
                        tags: Vec::new(),
                    },
                },
            )
            .expect("submitted")
    };
    let stale = input("deliver-1-0", "stale task text");
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, stale).is_some()
    });
    assert_eq!(
        command_outcome(&store, stale),
        Some(Outcome::Failed(
            "typed under an earlier contract".to_string()
        ))
    );
    assert_eq!(typed(&store, stale), 0, "a refused input types nothing");
    let current = input("deliver-1-0-retry-1", "the task text");
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, current).is_some()
    });
    assert_eq!(command_outcome(&store, current), Some(Outcome::Succeeded));
    assert_eq!(typed(&store, current), 1);
    let calls = hook.calls.lock().expect("calls").clone();
    let [(_, launched_in, ..), stale_call, current_call] = calls.as_slice() else {
        panic!("the start, then each input once: {calls:?}");
    };
    for (call, command) in [(stale_call, stale), (current_call, current)] {
        assert_eq!(
            call,
            &(command, launched_in.clone(), true, 1),
            "in the running execution's mounted workspace"
        );
    }
}
