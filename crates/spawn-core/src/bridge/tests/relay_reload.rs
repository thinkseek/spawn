#![cfg(test)]
//! A reloaded relay reaches the starts already prepared and waiting for
//! their mounts (`Bridge::set_model_relay`), not only the starts prepared
//! after it. When the relay is removed, an unlabelled cheap prepared start
//! is rewritten with no relay and its resume recheck fails it cleanly
//! instead of launching through the removed endpoint.

use std::net::TcpListener;
use std::sync::Arc;

use super::rig::{command_outcome, drive_work};
use super::{Bridge, BridgeConfig};
use crate::bridge::config::ModelRelay;
use crate::bridge::prompt_state::PreparedStart;
use crate::command::{Claimed, CommandAction, Outcome, Submission};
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

/// A minimal leased start for a direct `Bridge::engine_settings` call.
fn claimed_cheap() -> Claimed {
    Claimed {
        command_id: CommandId(42),
        attempt: 1,
        agent_id: AgentId::new("agent_settings_r3").expect("agent"),
        session_id: SessionId::new("session_settings_r3").expect("session"),
        principal: "tester".to_string(),
        created_at_ms: 0,
        action: serde_json::json!({"type": "start", "engine": ENGINE, "prompt": "go"}),
    }
}

/// R3 P1-6: the message helper is pure (it opens no socket) and carries the
/// relay origin for a configured endpoint and the missing-relay guidance
/// when none is configured.
#[test]
fn cheap_relay_blocked_message_is_pure_and_canonical() {
    let message = super::super::session_setup::cheap_relay_blocked_message(Some(&relay(
        "http://127.0.0.1:8791",
    )));
    assert!(
        message.contains("the cheap profile needs the model relay"),
        "{message}"
    );
    assert!(message.contains("is unreachable"), "{message}");
    assert!(message.contains("127.0.0.1:8791"), "{message}");

    let none = super::super::session_setup::cheap_relay_blocked_message(None);
    assert!(
        none.contains("none is configured (SPAWN_MODEL_RELAY)"),
        "{none}"
    );

    // The shared probe helper still gates on the single probe: a live
    // listener is reachable and a cheap unlabelled start is not blocked.
    let up = TcpListener::bind("127.0.0.1:0").expect("a live relay port");
    let port = up.local_addr().expect("addr").port();
    let live = relay(&format!("http://127.0.0.1:{port}"));
    assert!(live.reachable(), "the listener accepts the probe");
    assert_eq!(
        super::super::session_setup::cheap_relay_blocked(Some(&live), ModelProfile::Cheap, None),
        None
    );
    // A labelled or default start never probes the relay for the cheap gate.
    let dead = relay("http://127.0.0.1:1");
    assert_eq!(
        super::super::session_setup::cheap_relay_blocked(
            Some(&dead),
            ModelProfile::Cheap,
            Some("gemini-pro")
        ),
        None
    );
    assert_eq!(
        super::super::session_setup::cheap_relay_blocked(Some(&dead), ModelProfile::Default, None),
        None
    );
    drop(up);
}

/// R3 P1-6: `engine_settings` samples reachability exactly once. When that
/// first probe fails the Cheap arm returns the canonical message as `Err`
/// cleanly — with no second probe and no `.expect()` that could panic if the
/// relay recovered between the two probes (the R2 defect). The relay then
/// comes back on the same endpoint and the next call succeeds.
#[test]
fn engine_settings_cheap_dead_relay_errors_cleanly_then_recovers() {
    // A port with no listener: the loopback connect is refused immediately.
    let down = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = down.local_addr().expect("local addr").port();
    drop(down);

    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("relay-settings-r3", clock));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store,
        BridgeConfig::new("tester"),
    );
    bridge.set_model_relay(Some(relay(&format!("http://127.0.0.1:{port}"))));
    let claimed = claimed_cheap();

    // The single sampled probe fails: the result is a clean Err carrying the
    // pure message. A panic here (old double-probe `.expect()` path) fails
    // the test outright.
    let mut report = super::super::report::TickReport::default();
    let error = bridge
        .engine_settings(&claimed, ModelProfile::Cheap, &mut report)
        .expect_err("a cheap start behind a dead relay is refused");
    assert!(
        error.contains("the cheap profile needs the model relay"),
        "{error}"
    );
    assert!(error.contains("is unreachable"), "{error}");
    assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");

    // The relay recovers immediately on the same endpoint; the next call
    // samples it once and returns the launch settings.
    let _up = TcpListener::bind(("127.0.0.1", port)).expect("the relay recovers on the same port");
    let mut report = super::super::report::TickReport::default();
    let (out_relay, _config_dir, summary) = bridge
        .engine_settings(&claimed, ModelProfile::Cheap, &mut report)
        .expect("the recovered relay serves the cheap start");
    assert_eq!(
        out_relay.as_ref().map(|r| r.url.as_str()),
        Some(format!("http://127.0.0.1:{port}").as_str())
    );
    assert_eq!(summary.relay_url, Some(format!("http://127.0.0.1:{port}")));
}
