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
