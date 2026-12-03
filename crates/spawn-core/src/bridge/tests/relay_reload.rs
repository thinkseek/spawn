#![cfg(test)]
//! A reloaded relay reaches the starts already prepared and waiting for
//! their mounts (`Bridge::set_model_relay`), not only the starts prepared
//! after it. When the relay is removed, an unlabelled cheap prepared start
//! is rewritten with no relay and its resume recheck fails it cleanly
//! instead of launching through the removed endpoint.

use std::sync::Arc;

use super::rig::{command_outcome, drive_work};
use super::{Bridge, BridgeConfig};
use crate::bridge::config::ModelRelay;
use crate::bridge::prompt_state::PreparedStart;
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{ENGINE, EventKind, GlobalPosition, LaunchSummary, ModelProfile};
use crate::id::{AgentId, CommandId, IdempotencyKey, Principal, SessionId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog};
use crate::time::{ManualClock, Timestamp};

fn relay(url: &str) -> ModelRelay {
    ModelRelay {
        url: url.to_string(),
        cheap_model: "cheap".to_string(),
        small_model: "small".to_string(),
        default_model: None,
        sonnet_model: None,
        opus_model: None,
        subagent_model: None,
    }
}

fn prepared(model: ModelProfile, label: Option<&str>, behind: &ModelRelay) -> PreparedStart {
    let (relay, config_dir, launch) = super::super::session_setup::launch_settings(
        Some(behind),
        model,
        Some("/config".to_string()),
    );
    PreparedStart {
        driver: crate::driver::driver_or_default(crate::driver::DEFAULT),
        relay,
        config_dir,
        launch,
        model,
        model_label: label.map(str::to_string),
        fork: None,
    }
}

#[test]
fn a_reloaded_relay_reaches_the_prepared_starts_still_waiting_for_their_mounts() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("relay", clock));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store,
        BridgeConfig::new("tester"),
    );
    let old = relay("http://127.0.0.1:8791");
    let new = relay("http://127.0.0.1:9791");
    let (default, cheap, labelled) = (CommandId(1), CommandId(2), CommandId(3));
    bridge
        .prepared
        .insert(default, prepared(ModelProfile::Default, None, &old));
    bridge
        .prepared
        .insert(cheap, prepared(ModelProfile::Cheap, None, &old));
    bridge.prepared.insert(
        labelled,
        prepared(ModelProfile::Default, Some("gemini"), &old),
    );
    bridge.set_model_relay(Some(new.clone()));
    let origin = LaunchSummary::relay_origin(&new.url);
    for id in [default, cheap] {
        let start = &bridge.prepared[&id];
        assert_eq!(
            start.relay.as_ref(),
            Some(&new),
            "{id:?} launches behind the new relay"
        );
        assert_eq!(start.launch.relay_url, origin, "{id:?} records it");
        assert_eq!(start.config_dir.as_deref(), Some("/config"));
    }
    assert_eq!(
        bridge.prepared[&labelled].relay.as_ref(),
        Some(&old),
        "an engine told its model keeps what it was prepared with"
    );
    bridge.set_model_relay(None);
    let start = &bridge.prepared[&default];
    assert_eq!(
        start.relay, None,
        "the relay turned off: Claude Code's own settings"
    );
    assert_eq!(start.launch.relay_url, None);
    let cheap = &bridge.prepared[&cheap];
    assert_eq!(
        cheap.relay, None,
        "the cheap prepared start is rewritten with the relay removed; its \
         resume recheck fails it cleanly rather than keeping the gone endpoint"
    );
    assert_eq!(cheap.launch.relay_url, None);
    assert_eq!(cheap.launch.model, None);
}

/// Submit one unlabelled cheap-profile start over the in-memory queue and
/// return its command id (the rig's `submit_resumable_start` hardcodes
/// `model: None`).
fn submit_cheap_start(store: &Arc<MemoryStore>) -> CommandId {
    store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_relay_resume").expect("agent"),
                session_id: SessionId::new("session_relay_resume").expect("session"),
                idempotency_key: IdempotencyKey::new("start-relay-resume").expect("key"),
                action: CommandAction::Start {
                    engine: ENGINE.to_string(),
                    prompt: "go".to_string(),
                    parent_session_id: None,
                    from: None,
                    model: Some(ModelProfile::Cheap),
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit")
}

#[test]
fn a_cheap_prepared_start_fails_resume_cleanly_after_its_relay_is_removed() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("relay-resume", clock));
    let id = submit_cheap_start(&store);
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    );
    // The start was prepared behind a live relay and is still waiting for
    // its mount when the reload removes the relay.
    bridge.prepared.insert(
        id,
        prepared(ModelProfile::Cheap, None, &relay("http://127.0.0.1:8791")),
    );
    bridge.set_model_relay(None);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    let Some(Outcome::Failed(error)) = command_outcome(&store, id) else {
        panic!("the removed relay must fail the prepared cheap start");
    };
    assert!(
        error.contains(
            "the cheap profile needs the model relay, and none is configured \
             (SPAWN_MODEL_RELAY)"
        ),
        "the canonical message reaches the command outcome: {error}"
    );
    assert!(
        !bridge.prepared.contains_key(&id),
        "the stale prepared start is dropped"
    );
    let launched = store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .any(|record| {
            matches!(
                record.event.kind,
                EventKind::ExecutionStarted { command_id, .. } if command_id == id
            )
        });
    assert!(!launched, "no execution launches through the removed relay");
}
