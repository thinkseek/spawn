#![cfg(test)]

use std::sync::Arc;

use super::agy_rig::{
    AGY_HOME, FakeView, agy_config, agy_idle, agy_reading, records, submit_agy_start,
    submit_agy_start_on,
};
use super::hosts::Witnessed;
use super::rig::{command_outcome, drive_work};
use super::{Bridge, BridgeConfig, ENGINE_UNAVAILABLE, EngineViewPolicy};
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{EventKind, NewEvent, Source};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, TerminalHost};
use crate::time::{ManualClock, Timestamp};

/// agy has no deny rules of its own (`Guard::Sandbox`): with the view
/// required (the default) and none on the host, its start is refused
/// as `engine_unavailable` before anything is mounted or launched.
#[test]
fn agy_without_a_filesystem_view_is_refused_as_engine_unavailable() {
    let mut config = agy_config(Some("gemini-3.8-flash-low"));
    config.engine_view = EngineViewPolicy::unconfigured();
    let why = agy_failure(config, true);
    assert!(why.starts_with(ENGINE_UNAVAILABLE), "{why}");
    assert!(why.contains("filesystem view"), "{why}");
    let mut config = agy_config(Some("gemini-3.8-flash-low"));
    config.engine_view = EngineViewPolicy::Required(Err("bwrap is not installed".to_string()));
    let why = agy_failure(config, true);
    assert!(why.contains("bwrap is not installed"), "{why}");
}

/// A view that cannot be made for one launch fails that start as
/// `engine_unavailable`: the terminal is never started.
#[test]
fn a_view_refused_at_the_launch_starts_nothing() {
    let mut config = agy_config(Some("gemini-3.8-flash-low"));
    config.engine_view = EngineViewPolicy::Required(Ok(Arc::new(FakeView {
        refuse: Some("the workspace holds a mask".to_string()),
        ..FakeView::default()
    })));
    let why = agy_failure(config, true);
    assert!(why.starts_with(ENGINE_UNAVAILABLE), "{why}");
    assert!(why.contains("the workspace holds a mask"), "{why}");
}

/// agy runs inside the view: the launch's program is the view's, and
/// the runner with agy's own words follows its `--`; the view is asked
/// for agy's workspace and home. Under `SPAWN_ENGINE_VIEW=off` it runs
/// as before, with no view.
#[test]
fn agy_runs_inside_the_filesystem_view_unless_it_is_off() {
    for off in [false, true] {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let host = Witnessed::over(store.clone());
        host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
        let id = submit_agy_start_on(&store, "hello", Some("gemini-3.8-pro"));
        let view = Arc::new(FakeView::default());
        let mut config = agy_config(None);
        config.engine_view = if off {
            EngineViewPolicy::Off
        } else {
            EngineViewPolicy::Required(Ok(view.clone()))
        };
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            host.clone(),
            config,
        )
        .with_clock(clock);
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, id).is_some()
        });
        assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
        let launch = store.launches().pop().expect("launched");
        if off {
            assert_eq!(launch.program, "spawn");
            assert_eq!(launch.arguments[..3], ["run", "--", "/opt/agy/bin/agy"]);
            assert!(view.asked.lock().expect("asked").is_empty());
            continue;
        }
        assert_eq!(launch.program, "/usr/bin/bwrap");
        assert_eq!(
            launch.arguments[..7],
            [
                "--unshare-pid",
                "--chdir",
                launch.cwd.as_str(),
                "--",
                "spawn",
                "run",
                "--"
            ]
        );
        assert_eq!(launch.arguments[7], "/opt/agy/bin/agy");
        assert!(!launch.arguments.iter().any(|word| word == "--new-session"));
        let asked = view.asked.lock().expect("asked").clone();
        assert_eq!(
            asked,
            vec![("agy".to_string(), launch.cwd.clone(), AGY_HOME.to_string())]
        );
    }
}

fn agy_failure(config: BridgeConfig, witness: bool) -> String {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let terminals: Arc<dyn TerminalHost> = if witness {
        let host = Witnessed::over(store.clone());
        host.set(agy_reading(None, crate::port::AgentStatus::Unknown, 0));
        host
    } else {
        store.clone()
    };
    let id = submit_agy_start(&store, "hello");
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        terminals,
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert!(
        store.launches().is_empty(),
        "a refused engine is never launched"
    );
    match command_outcome(&store, id) {
        Some(Outcome::Failed(why)) => why,
        other => panic!("refused, not {other:?}"),
    }
}

/// agy runs only where the host enables it (`SPAWN_ENGINES`), with its
/// model named, on a host that reads agents (Herdr): landing it starts
/// nothing anywhere else.
#[test]
fn agy_is_refused_unless_enabled_named_a_model_and_on_an_agent_host() {
    let why = agy_failure(BridgeConfig::new("tester"), true);
    assert!(why.contains("engine agy is not enabled"), "{why}");
    let why = agy_failure(agy_config(None), true);
    assert!(why.contains("SPAWN_AGY_MODEL"), "{why}");
    let why = agy_failure(agy_config(Some("gemini-3.8-flash-low")), false);
    assert!(
        why.contains("engine agy needs the herdr terminal backend"),
        "{why}"
    );
}

/// The start's `model_label` (the task's preset's) is agy's `--model`,
/// on a host that names none (`SPAWN_AGY_MODEL` unset) or another.
#[test]
fn agy_starts_on_the_starts_model_label_over_the_hosts() {
    for host_model in [None, Some("gemini-3.8-flash-low")] {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let host = Witnessed::over(store.clone());
        host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
        let id = submit_agy_start_on(&store, "hello", Some("gemini-3.8-pro"));
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            host.clone(),
            agy_config(host_model),
        )
        .with_clock(clock);
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, id).is_some()
        });
        assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
        let launch = store.launches().pop().expect("launched");
        let arguments = launch.arguments.join(" ");
        assert!(
            arguments.contains("/opt/agy/bin/agy --model gemini-3.8-pro --dangerously"),
            "{host_model:?}: {arguments}"
        );
    }
}

/// agy's "is not recognized as a known model" line fails the start at
/// once: it never waits on, nor types into, an engine on a model nobody
/// chose.
#[test]
fn agys_unknown_model_line_fails_the_start() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let id = submit_agy_start_on(&store, "hello", Some("gemini-9"));
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        &format!(
            "Warning: model \"gemini-9\" is not recognized as a known model\n{}",
            agy_idle()
        ),
    );
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        agy_config(None),
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    match command_outcome(&store, id) {
        Some(Outcome::Failed(why)) => {
            assert!(why.contains("is not recognized as a known model"), "{why}");
        }
        other => panic!("failed, not {other:?}"),
    }
    assert!(
        store.submitted_held().is_empty(),
        "nothing typed into an engine on an unchosen model"
    );
}

/// An agy session whose execution started on `gemini-3.8-pro` (its
/// launch summary), bound to `conv-1`, and stopped.
fn seed_stopped_agy(store: &Arc<MemoryStore>) -> (AgentId, SessionId) {
    let agent = AgentId::new("agent_agy").expect("agent");
    let session = SessionId::new("session_agy").expect("session");
    let earlier = ExecutionId::for_command(CommandId(900));
    let event = |key: &str, kind: EventKind| NewEvent {
        agent_id: agent.clone(),
        session_id: session.clone(),
        execution_id: Some(earlier.clone()),
        source: Source::Bridge,
        source_event_id: Some(format!("{earlier}:{key}")),
        kind,
    };
    store
        .append(event(
            "started",
            EventKind::ExecutionStarted {
                engine: "agy".to_string(),
                workspace: WorkspaceId::new("agent_agy:/workspaces/agent_agy").expect("workspace"),
                command_id: CommandId(900),
                fork: None,
                model: crate::event::ModelProfile::Default,
                transcript_from: None,
                launch: Some(crate::event::LaunchSummary {
                    model: Some("gemini-3.8-pro".to_string()),
                    ..crate::event::LaunchSummary::default()
                }),
            },
        ))
        .expect("started");
    store
        .append(event(
            "native",
            EventKind::NativeSessionStarted {
                engine: "agy".to_string(),
                native_session_id: "conv-1".to_string(),
                transcript_path: None,
                engine_version: None,
            },
        ))
        .expect("native");
    store
        .append(event(
            "ended",
            EventKind::ExecutionEnded {
                cause: crate::event::EndCause::Stopped,
                exit_code: Some(0),
                signal: None,
                evidence: None,
            },
        ))
        .expect("ended");
    (agent, session)
}

/// Review 589, must-fix 1: a resumed agy session runs the model label
/// its last execution started on (its `execution.started` launch
/// model), over the host's `SPAWN_AGY_MODEL` and with it unset: a
/// revision stays on its preset's model.
#[test]
fn a_resumed_agy_session_runs_the_label_it_last_started_on() {
    for host_model in [None, Some("gemini-3.8-flash-low")] {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let host = Witnessed::over(store.clone());
        host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
        let (agent, session) = seed_stopped_agy(&store);
        let id = store
            .submit(
                &Principal::new("tester").expect("principal"),
                &Submission {
                    agent_id: agent.clone(),
                    session_id: session.clone(),
                    idempotency_key: IdempotencyKey::new("resume-agy").expect("key"),
                    action: CommandAction::Resume {
                        prompt: None,
                        model: None,
                    },
                },
            )
            .expect("submit");
        store.set_pane(
            &TerminalName::for_execution(&ExecutionId::for_command(id)),
            &agy_idle(),
        );
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            host.clone(),
            agy_config(host_model),
        )
        .with_clock(clock);
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, id).is_some()
        });
        assert_eq!(
            command_outcome(&store, id),
            Some(Outcome::Succeeded),
            "{host_model:?}"
        );
        let launch = store.launches().pop().expect("launched");
        let arguments = launch.arguments.join(" ");
        assert!(
            arguments.contains("--conversation conv-1 --model gemini-3.8-pro --dangerously"),
            "{host_model:?}: {arguments}"
        );
        // The resume records the label it ran on, so the next resume
        // runs it too.
        let resumed = records(&store)
            .into_iter()
            .filter_map(|record| match record.event.kind {
                EventKind::ExecutionStarted { launch, .. } => launch,
                _ => None,
            })
            .next_back()
            .expect("a launch summary");
        assert_eq!(resumed.model.as_deref(), Some("gemini-3.8-pro"));
        assert_eq!(resumed.relay_url, None);
    }
}
