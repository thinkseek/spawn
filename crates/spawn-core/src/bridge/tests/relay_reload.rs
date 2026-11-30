#![cfg(test)]
//! A reloaded relay reaches the starts already prepared and waiting for
//! their mounts (`Bridge::set_model_relay`), not only the starts prepared
//! after it.

use std::sync::Arc;

use super::{Bridge, BridgeConfig};
use crate::bridge::config::ModelRelay;
use crate::bridge::prompt_state::PreparedStart;
use crate::event::{LaunchSummary, ModelProfile};
use crate::id::CommandId;
use crate::memory::MemoryStore;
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
    assert_eq!(
        bridge.prepared[&cheap].relay.as_ref(),
        Some(&new),
        "a cheap start has no launch without a relay: it keeps its own"
    );
}
