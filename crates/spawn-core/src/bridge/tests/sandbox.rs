#![cfg(test)]

use std::sync::Arc;

use super::agy_rig::FakeView;
use super::hosts::READY;
use super::rig::{command_outcome, drive_work, submit_resumable_start};
use super::{Bridge, BridgeConfig, EngineViewPolicy};
use crate::command::Outcome;
use crate::memory::MemoryStore;
use crate::time::{ManualClock, Timestamp};

/// Claude Code keeps its deny rules (`Guard::Settings`) and never runs
/// in the filesystem view, whatever the host's view policy: with no
/// view at all (the default) it still starts, as the plain runner.
#[test]
fn claude_code_never_runs_in_the_filesystem_view() {
    let policies = [
        EngineViewPolicy::unconfigured(),
        EngineViewPolicy::Required(Ok(Arc::new(FakeView::default()))),
    ];
    for (number, policy) in (1_u64..).zip(policies) {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let id = submit_resumable_start(&store, number, "hello", READY);
        let mut config = BridgeConfig::new("tester");
        config.engine_view = policy;
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            config,
        )
        .with_clock(clock);
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, id).is_some()
        });
        assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
        let launch = store.launches().pop().expect("launched");
        assert_eq!(launch.program, "spawn");
        assert_eq!(launch.arguments[..2], ["run", "--"]);
    }
}

#[test]
fn claude_sandbox_wraps_launch_and_hashes_canonical_workspace_transcript() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "hello sandbox claude", READY);
    let view = Arc::new(FakeView {
        canonical_workspace: Some(std::path::PathBuf::from("/workspace")),
        ..Default::default()
    });
    let mut config = BridgeConfig::new("tester");
    config.claude_projects = "/home/tester/.claude/projects".to_string();
    config.claude_sandbox = true;
    config.engine_view = EngineViewPolicy::Required(Ok(view.clone()));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let launch = store.launches().pop().expect("launched");
    assert_eq!(launch.program, "/usr/bin/bwrap");
    assert!(launch.arguments.iter().any(|arg| arg == "/workspace"));
    let asked = view.asked.lock().expect("asked");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "claude");
    assert_eq!(asked[0].2, "/home/tester/.claude");
    let transcript = bridge.transcript_of(
        crate::driver::driver_or_default("claude"),
        &launch.workspace,
        Some("agent_1"),
        "sess-1",
    );
    assert!(
        transcript.contains("/-workspace/sess-1.jsonl"),
        "expected canonical /workspace hash in {transcript}"
    );
}

/// Issue #79: with a fleet-owned Claude Code directory
/// (`SPAWN_CLAUDE_CONFIG_DIR`, handed over as `CLAUDE_CONFIG_DIR`), the
/// sandboxed engine's view is built from that directory, not from
/// `~/.claude`, and the engine gets it in its environment and its deny
/// rules.
#[test]
fn claude_sandbox_views_the_fleet_owned_claude_directory() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let id = submit_resumable_start(&store, 1, "hello fleet claude", READY);
    let view = Arc::new(FakeView {
        canonical_workspace: Some(std::path::PathBuf::from("/workspace")),
        ..Default::default()
    });
    let mut config = BridgeConfig::new("tester");
    config.claude_projects = "/srv/fleet-claude/projects".to_string();
    config.claude_sandbox = true;
    config.environment.push((
        "CLAUDE_CONFIG_DIR".to_string(),
        "/srv/fleet-claude".to_string(),
    ));
    config.engine_view = EngineViewPolicy::Required(Ok(view.clone()));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let launch = store.launches().pop().expect("launched");
    assert_eq!(launch.program, "/usr/bin/bwrap");
    let asked = view.asked.lock().expect("asked");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].2, "/srv/fleet-claude");
    assert!(
        launch
            .environment
            .iter()
            .any(|(name, value)| name == "CLAUDE_CONFIG_DIR" && value == "/srv/fleet-claude"),
        "{:?}",
        launch.environment
    );
    assert!(
        launch
            .arguments
            .iter()
            .any(|arg| arg.contains("/srv/fleet-claude/.credentials")),
        "{:?}",
        launch.arguments
    );
}

/// A relay address whose `/healthz` says it serves CCR, answering every
/// request so for the rest of the test run.
fn ccr_ready_relay() -> String {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
                    head.push(byte[0]);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
                      {\"ok\":true,\"ccr_ready\":true}",
                );
            });
        }
    });
    url
}

/// A `ccr` start (Claude Code on Seed Serving) on `store`, with its pane
/// ready, and a config that enables ccr through a relay that serves CCR.
fn ccr_start(store: &Arc<MemoryStore>) -> (crate::id::CommandId, BridgeConfig) {
    use crate::command::{CommandAction, Submission};
    use crate::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName};
    use crate::port::CommandQueue;
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_ccr").expect("agent"),
                session_id: SessionId::new("session_ccr").expect("session"),
                idempotency_key: IdempotencyKey::new("start-ccr").expect("key"),
                action: CommandAction::Start {
                    engine: crate::driver::CCR_ID.to_string(),
                    prompt: "hello seed".to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: Some("model_api/seed-serving-dev-test-20261128".to_string()),
                },
            },
        )
        .expect("submit");
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        READY,
    );
    let mut config = BridgeConfig::new("tester");
    config.claude_projects = "/home/tester/.claude/projects".to_string();
    config.claude_sandbox = true;
    config.model_relay = Some(crate::bridge::ModelRelay {
        url: ccr_ready_relay(),
        ..crate::bridge::ModelRelay::default()
    });
    config.engines = vec![(
        crate::driver::CCR_ID.to_string(),
        crate::driver::EngineHome {
            program: "/opt/claude/bin/claude".to_string(),
            sessions: "/home/tester/.claude/projects".to_string(),
            model: None,
            data_dir: None,
            isolate_brain: false,
        },
    )];
    (id, config)
}

/// `SPAWN_CLAUDE_SANDBOX=1` covers `ccr`, which is Claude Code: its launch
/// is wrapped in the view, asked for as Claude Code's, with Claude Code's
/// home.
#[test]
fn claude_sandbox_wraps_a_ccr_launch_as_claude_codes() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let (id, mut config) = ccr_start(&store);
    let view = Arc::new(FakeView::default());
    config.engine_view = EngineViewPolicy::Required(Ok(view.clone()));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let launch = store.launches().pop().expect("launched");
    assert_eq!(launch.program, "/usr/bin/bwrap");
    assert!(
        launch
            .arguments
            .iter()
            .any(|arg| arg == "/opt/claude/bin/claude"),
        "{:?}",
        launch.arguments
    );
    let asked = view.asked.lock().expect("asked");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "claude");
    assert_eq!(asked[0].2, "/home/tester/.claude");
}

/// With `SPAWN_CLAUDE_SANDBOX=1` and no view on the host, a `ccr` start is
/// refused as `engine_unavailable`, never launched outside the view.
#[test]
fn claude_sandbox_refuses_a_ccr_start_without_a_view() {
    for policy in [
        EngineViewPolicy::unconfigured(),
        EngineViewPolicy::Required(Err("bwrap is not installed".to_string())),
    ] {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let (id, mut config) = ccr_start(&store);
        config.engine_view = policy;
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            config,
        )
        .with_clock(clock);
        drive_work(&mut bridge, &store, || {
            command_outcome(&store, id).is_some()
        });
        match command_outcome(&store, id) {
            Some(Outcome::Failed(why)) => {
                assert!(why.starts_with(super::ENGINE_UNAVAILABLE), "{why}");
                assert!(why.contains("engine ccr"), "{why}");
            }
            other => panic!("refused, not {other:?}"),
        }
        assert!(
            store.launches().is_empty(),
            "never launched outside the view"
        );
    }
}
