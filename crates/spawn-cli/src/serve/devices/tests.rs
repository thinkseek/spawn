//! The device relay: its state machine on a relay of its own (any clock),
//! then its routes through a real server over the in-memory device store.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::{
    Action, ActionKind, DeviceState, Direction, EndReason, GlobalKind, Heartbeat, Limits,
    MAX_BODY_BYTES, Outcome, REDACTED, Registration, Relay, RelayError, Report, Route,
    ScreenUpdate, parse_enqueue, parse_heartbeat, parse_poll, parse_registration, parse_report,
    parse_route,
};

const DEV: &str = "dev_0123456789abcdef";
const OTHER: &str = "dev_fedcba9876543210";
const THIRD: &str = "dev_00000000000000ff";
const PROFILE: &str = "profile-home";
const ELSEWHERE: &str = "profile-work";
const NOW: i64 = 1_000_000;

fn relay() -> Relay {
    Relay::new(Limits::DEFAULT)
}

fn registration() -> Registration {
    Registration {
        label: "Pixel 9".to_string(),
        app_version: Some("0.8.0".to_string()),
        capabilities: ActionKind::ALL.into_iter().collect(),
    }
}

fn beat(state: DeviceState, screen: ScreenUpdate) -> Heartbeat {
    Heartbeat {
        state,
        active_package: Some("com.example.mail".to_string()),
        screen,
    }
}

fn report(outcome: Outcome, screen: ScreenUpdate) -> Report {
    Report {
        outcome,
        message: None,
        screen,
    }
}

/// `device` registered on [`PROFILE`] and ready.
fn ready(relay: &Relay, device: &str, now: i64) {
    relay
        .register(device, PROFILE, registration(), now)
        .expect("registered");
    relay
        .heartbeat(
            device,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Keep),
            now,
        )
        .expect("ready");
}

fn click(node: &str) -> Action {
    Action::ClickNode {
        node_id: node.to_string(),
    }
}

fn command_id(answer: &Value) -> String {
    answer["command"]["command_id"]
        .as_str()
        .expect("a command id")
        .to_string()
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().expect("a JSON object")
}

/// Wait until `n` polls wait on `relay`.
fn until_waiting(relay: &Relay, n: usize) {
    let until = Instant::now() + Duration::from_secs(5);
    while relay.lock().waiters != n {
        assert!(Instant::now() < until, "{n} polls wait");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One poll of `device` waiting `wait` on its own thread.
fn waiting_poll(
    relay: &Arc<Relay>,
    device: &'static str,
    wait: Duration,
) -> std::thread::JoinHandle<Result<Value, RelayError>> {
    let relay = Arc::clone(relay);
    std::thread::spawn(move || relay.poll(device, PROFILE, 1, wait, NOW))
}

#[test]
#[allow(clippy::too_many_lines)]
fn register_heartbeat_enqueue_poll_result_and_screen_is_one_lifecycle() {
    let relay = relay();
    let registered = relay
        .register(DEV, PROFILE, registration(), NOW)
        .expect("registered");
    assert_eq!(registered["device_id"], DEV);
    assert_eq!(
        registered["state"], "paused",
        "a new session delivers nothing yet"
    );
    assert_eq!(
        registered["limits"]["max_screen_bytes"],
        Limits::DEFAULT.max_screen_bytes
    );
    assert_eq!(
        relay.enqueue(DEV, click("n1"), NOW),
        Err(RelayError::DevicePaused)
    );

    let first = json!({ "id": "root", "children": [{ "id": "n1", "text": "Send" }] });
    let answer = relay
        .heartbeat(
            DEV,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Replace(first.to_string())),
            NOW + 1,
        )
        .expect("heartbeat");
    assert_eq!(answer["state"], "ready");
    assert_eq!(answer["queued"], 0);

    let typed = Action::InputText {
        node_id: "n1".to_string(),
        text: "hunter2".to_string(),
    };
    let queued = relay.enqueue(DEV, typed, NOW + 2).expect("queued");
    let id = command_id(&queued);
    assert_eq!(queued["command"]["status"], "queued");
    assert_eq!(
        queued["command"]["action"]["text"], REDACTED,
        "an operator's view never shows a typed text"
    );

    let polled = relay
        .poll(DEV, PROFILE, 4, Duration::ZERO, NOW + 3)
        .expect("polled");
    let commands = polled["commands"].as_array().expect("commands");
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["command_id"], id.as_str());
    assert_eq!(
        commands[0]["action"],
        json!({ "action": "input_text", "node_id": "n1", "text": "hunter2" }),
        "the phone gets the action as its android_gui codec reads it"
    );
    assert_eq!(
        commands[0]["expires_at_ms"],
        NOW + 2 + Limits::DEFAULT.command_ttl_ms
    );
    assert_eq!(
        relay
            .poll(DEV, PROFILE, 4, Duration::ZERO, NOW + 3)
            .expect("polled")["commands"],
        json!([]),
        "a delivered command is delivered once"
    );

    let second = json!({ "id": "root", "children": [] });
    let reported = relay
        .report(
            DEV,
            PROFILE,
            &id,
            Report {
                outcome: Outcome::Executed,
                message: Some("typed".to_string()),
                screen: ScreenUpdate::Replace(second.to_string()),
            },
            NOW + 4,
        )
        .expect("reported");
    assert_eq!(reported["replayed"], false);
    assert_eq!(reported["command"]["outcome"], "executed");
    assert_eq!(reported["command"]["message"], "typed");
    let again = relay
        .report(
            DEV,
            PROFILE,
            &id,
            report(Outcome::Failed, ScreenUpdate::Keep),
            NOW + 5,
        )
        .expect("a retried report");
    assert_eq!(again["replayed"], true);
    assert_eq!(
        again["command"]["outcome"], "executed",
        "the first one stands"
    );

    let screen = relay.screen(DEV, NOW + 6).expect("screen");
    assert_eq!(screen["screen"], second);
    assert_eq!(screen["captured_at_ms"], NOW + 4);
    assert_eq!(screen["active_package"], "com.example.mail");
    assert_eq!(screen["commands"][0]["status"], "finished");
    assert!(!screen.to_string().contains("hunter2"), "{screen}");

    let list = relay.list(NOW + 6);
    let row = &list["devices"][0];
    assert_eq!(row["device_id"], DEV);
    assert_eq!(row["session"], "live");
    assert_eq!(row["label"], "Pixel 9");
    assert_eq!(row["online"], true);
    assert_eq!(row["queued"], 0);
    assert_eq!(row["screen_bytes"], second.to_string().len());
    assert!(
        !list.to_string().contains(PROFILE),
        "no view names the profile: {list}"
    );
}

#[test]
fn revoke_drops_pending_commands_and_wipes_the_screen_at_once() {
    let relay = relay();
    ready(&relay, DEV, NOW);
    relay
        .heartbeat(
            DEV,
            PROFILE,
            beat(
                DeviceState::Ready,
                ScreenUpdate::Replace(json!({ "id": "root" }).to_string()),
            ),
            NOW,
        )
        .expect("screen");
    let delivered = command_id(&relay.enqueue(DEV, click("a"), NOW).expect("queued"));
    relay
        .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
        .expect("one delivered");
    relay.enqueue(DEV, click("b"), NOW).expect("one queued");

    let revoked = relay.revoke(DEV, NOW + 1).expect("revoked");
    assert_eq!(revoked["session"], "ended");
    assert_eq!(revoked["reason"], "revoked");
    assert_eq!(revoked["cancelled"], 2, "the delivered and the queued one");

    let ended = Err(RelayError::Ended(EndReason::Revoked));
    assert_eq!(relay.screen(DEV, NOW + 2), ended);
    assert_eq!(
        relay.heartbeat(
            DEV,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Keep),
            NOW + 2
        ),
        ended
    );
    assert_eq!(relay.poll(DEV, PROFILE, 1, Duration::ZERO, NOW + 2), ended);
    assert_eq!(
        relay.report(
            DEV,
            PROFILE,
            &delivered,
            report(Outcome::Executed, ScreenUpdate::Keep),
            NOW + 2
        ),
        ended
    );
    assert_eq!(relay.enqueue(DEV, click("c"), NOW + 2), ended);
    let row = relay.list(NOW + 2)["devices"][0].clone();
    assert_eq!(
        row,
        json!({ "device_id": DEV, "session": "ended", "reason": "revoked", "ended_at_ms": NOW + 1 }),
        "nothing of the session is left"
    );
    assert_eq!(
        relay.revoke(DEV, NOW + 3).expect("again")["cancelled"],
        0,
        "revoking again changes nothing"
    );

    // Consent given anew on the phone: a clean session.
    relay
        .register(DEV, PROFILE, registration(), NOW + 4)
        .expect("registered again");
    let screen = relay.screen(DEV, NOW + 4).expect("screen");
    assert_eq!(screen["screen"], Value::Null);
    assert_eq!(screen["commands"], json!([]));
}

#[test]
fn a_call_naming_another_profile_ends_the_session_and_clears_it() {
    let relay = relay();
    ready(&relay, DEV, NOW);
    relay
        .heartbeat(
            DEV,
            PROFILE,
            beat(
                DeviceState::Ready,
                ScreenUpdate::Replace(json!({ "id": "root" }).to_string()),
            ),
            NOW,
        )
        .expect("screen");
    relay.enqueue(DEV, click("a"), NOW).expect("queued");

    let refused = relay.heartbeat(
        DEV,
        ELSEWHERE,
        beat(DeviceState::Ready, ScreenUpdate::Keep),
        NOW + 1,
    );
    assert_eq!(refused, Err(RelayError::ProfileMismatch));
    assert_eq!(RelayError::ProfileMismatch.status(), 409);
    let body = RelayError::ProfileMismatch.body().to_string();
    assert!(
        !body.contains(PROFILE) && !body.contains(ELSEWHERE),
        "no profile id is said back: {body}"
    );
    let ended = Err(RelayError::Ended(EndReason::ProfileMismatch));
    assert_eq!(relay.screen(DEV, NOW + 2), ended, "the screen is wiped");
    assert_eq!(
        relay.poll(DEV, PROFILE, 1, Duration::ZERO, NOW + 2),
        ended,
        "the registered profile is refused too: the session is over"
    );
    assert_eq!(
        relay.list(NOW + 2)["devices"][0]["reason"],
        "profile_mismatch"
    );

    // Poll and result check the profile too.
    for call in 0..2 {
        let relay = self::relay();
        ready(&relay, DEV, NOW);
        let id = command_id(&relay.enqueue(DEV, click("a"), NOW).expect("queued"));
        relay
            .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
            .expect("delivered");
        let refused = if call == 0 {
            relay.poll(DEV, ELSEWHERE, 1, Duration::ZERO, NOW)
        } else {
            relay.report(
                DEV,
                ELSEWHERE,
                &id,
                report(Outcome::Executed, ScreenUpdate::Keep),
                NOW,
            )
        };
        assert_eq!(refused, Err(RelayError::ProfileMismatch), "call {call}");
        assert_eq!(
            relay.screen(DEV, NOW),
            Err(RelayError::Ended(EndReason::ProfileMismatch))
        );
    }
}

#[test]
fn a_waiting_poll_wakes_for_a_command_a_revocation_a_mismatch_or_a_newer_poll() {
    let relay = Arc::new(relay());
    ready(&relay, DEV, NOW);

    let waiting = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    relay.enqueue(DEV, click("n1"), NOW).expect("queued");
    let got = waiting.join().expect("joined").expect("polled");
    assert_eq!(
        got["commands"][0]["action"],
        json!({ "action": "click_node", "node_id": "n1" })
    );
    until_waiting(&relay, 0);

    // A newer poll of the same device ends the older one's wait, empty.
    let older = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    let began = Instant::now();
    let newer = relay
        .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
        .expect("newer");
    assert_eq!(newer["commands"], json!([]));
    assert_eq!(
        older.join().expect("joined").expect("older")["commands"],
        json!([])
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );

    // A mismatch from elsewhere ends it with the session.
    let waiting = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    let _ = relay.heartbeat(
        DEV,
        ELSEWHERE,
        beat(DeviceState::Ready, ScreenUpdate::Keep),
        NOW,
    );
    assert_eq!(
        waiting.join().expect("joined"),
        Err(RelayError::Ended(EndReason::ProfileMismatch))
    );

    // A revocation ends it at once.
    ready(&relay, DEV, NOW);
    let waiting = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    let began = Instant::now();
    relay.revoke(DEV, NOW).expect("revoked");
    assert_eq!(
        waiting.join().expect("joined"),
        Err(RelayError::Ended(EndReason::Revoked))
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );

    // So does the token's revocation.
    ready(&relay, DEV, NOW);
    let waiting = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    relay.token_revoked(DEV, NOW);
    assert_eq!(
        waiting.join().expect("joined"),
        Err(RelayError::Ended(EndReason::TokenRevoked))
    );
    assert_eq!(relay.lock().waiters, 0);
}

#[test]
fn polls_are_bounded_in_wait_batch_and_number_waiting() {
    let relay = Arc::new(Relay::new(Limits {
        max_wait: Duration::from_millis(50),
        max_waiters: 1,
        ..Limits::DEFAULT
    }));
    ready(&relay, DEV, NOW);
    ready(&relay, OTHER, NOW);

    // The wait is clamped to the relay's longest.
    let began = Instant::now();
    let empty = relay
        .poll(DEV, PROFILE, 1, Duration::from_mins(1), NOW)
        .expect("polled");
    assert_eq!(empty, json!({ "commands": [] }));
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );

    // Past the waiting places, a poll returns at once and is told when to retry.
    let relay = Arc::new(Relay::new(Limits {
        max_waiters: 1,
        ..Limits::DEFAULT
    }));
    ready(&relay, DEV, NOW);
    ready(&relay, OTHER, NOW);
    let waiting = waiting_poll(&relay, DEV, Duration::from_secs(10));
    until_waiting(&relay, 1);
    let began = Instant::now();
    let refused = relay
        .poll(OTHER, PROFILE, 1, Duration::from_secs(10), NOW)
        .expect("polled");
    assert_eq!(refused["commands"], json!([]));
    assert_eq!(refused["retry_after_ms"], super::RETRY_AFTER_MS);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    relay.revoke(DEV, NOW).expect("revoked");
    let _ = waiting.join();

    // One poll takes at most the batch.
    for n in 0..6 {
        relay
            .enqueue(OTHER, click(&format!("n{n}")), NOW)
            .expect("queued");
    }
    let batch = relay
        .poll(OTHER, PROFILE, 100, Duration::ZERO, NOW)
        .expect("polled");
    assert_eq!(
        batch["commands"].as_array().map(Vec::len),
        Some(Limits::DEFAULT.max_poll_batch)
    );
}

#[test]
fn queue_devices_and_screen_are_bounded() {
    let relay = Relay::new(Limits {
        max_pending: 2,
        max_devices: 2,
        ..Limits::DEFAULT
    });
    ready(&relay, DEV, NOW);
    relay.enqueue(DEV, click("a"), NOW).expect("one");
    relay.enqueue(DEV, click("b"), NOW).expect("two");
    assert_eq!(
        relay.enqueue(DEV, click("c"), NOW),
        Err(RelayError::QueueFull)
    );
    assert_eq!(RelayError::QueueFull.status(), 429);
    // One finished frees a place.
    let polled = relay
        .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
        .expect("polled");
    let id = polled["commands"][0]["command_id"]
        .as_str()
        .expect("id")
        .to_string();
    relay
        .report(
            DEV,
            PROFILE,
            &id,
            report(Outcome::Denied, ScreenUpdate::Keep),
            NOW,
        )
        .expect("reported");
    relay.enqueue(DEV, click("c"), NOW).expect("a place again");

    // Devices: a third is refused while two are live; an ended one makes room.
    ready(&relay, OTHER, NOW);
    assert_eq!(
        relay.register(THIRD, PROFILE, registration(), NOW),
        Err(RelayError::RelayFull)
    );
    relay.revoke(OTHER, NOW).expect("revoked");
    relay
        .register(THIRD, PROFILE, registration(), NOW)
        .expect("the ended one makes room");

    // Screen trees past the limit are refused whole.
    let max = Limits::DEFAULT.max_screen_bytes;
    let big = json!({ "state": "ready", "screen": { "text": "x".repeat(max) } });
    assert!(matches!(
        parse_heartbeat(&object(&big), max),
        Err(RelayError::TooLarge(_))
    ));
    let big = json!({ "outcome": "executed", "screen": { "text": "x".repeat(max) } });
    assert!(matches!(
        parse_report(&object(&big), max),
        Err(RelayError::TooLarge(_))
    ));
    assert_eq!(RelayError::TooLarge(String::new()).status(), 413);
    assert!(MAX_BODY_BYTES > max, "a body holds a whole screen tree");
    let fits = json!({ "state": "ready", "screen": { "text": "x".repeat(max - 64) } });
    assert!(parse_heartbeat(&object(&fits), max).is_ok());
}

#[test]
fn commands_expire_and_silent_sessions_are_forgotten() {
    let relay = relay();
    let ttl = Limits::DEFAULT.command_ttl_ms;
    ready(&relay, DEV, NOW);
    relay.enqueue(DEV, click("a"), NOW).expect("queued");
    let id = command_id(&relay.enqueue(DEV, click("b"), NOW).expect("queued"));
    relay
        .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
        .expect("a delivered");
    let later = NOW + ttl + 1;
    assert_eq!(
        relay
            .poll(DEV, PROFILE, 4, Duration::ZERO, later)
            .expect("polled")["commands"],
        json!([]),
        "an expired command is never delivered"
    );
    let screen = relay.screen(DEV, later).expect("screen");
    let statuses: Vec<Value> = screen["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .map(|c| c["status"].clone())
        .collect();
    assert_eq!(statuses, vec![json!("expired"), json!("expired")]);
    let late = relay.report(
        DEV,
        PROFILE,
        &id,
        report(Outcome::Executed, ScreenUpdate::Keep),
        later,
    );
    assert_eq!(
        late,
        Err(RelayError::UnknownCommand),
        "b was never delivered"
    );

    let silent = NOW + Limits::DEFAULT.session_ttl_ms + 1;
    let relay = self::relay();
    ready(&relay, DEV, NOW);
    assert_eq!(
        relay.heartbeat(
            DEV,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Keep),
            silent
        ),
        Err(RelayError::NotRegistered),
        "a session not heard from is forgotten: register again"
    );
    relay
        .register(DEV, PROFILE, registration(), NOW)
        .expect("again");
    relay.revoke(DEV, NOW).expect("revoked");
    assert_eq!(
        relay.screen(DEV, NOW + Limits::DEFAULT.ended_ttl_ms + 1),
        Err(RelayError::UnknownDevice),
        "an ended session is remembered for a while only"
    );
}

#[test]
fn a_late_report_of_an_expired_delivered_command_is_recorded() {
    let relay = relay();
    ready(&relay, DEV, NOW);
    let id = command_id(&relay.enqueue(DEV, click("a"), NOW).expect("queued"));
    relay
        .poll(DEV, PROFILE, 1, Duration::ZERO, NOW)
        .expect("delivered");
    let later = NOW + Limits::DEFAULT.command_ttl_ms + 1;
    let late = relay
        .report(
            DEV,
            PROFILE,
            &id,
            report(Outcome::Executed, ScreenUpdate::Keep),
            later,
        )
        .expect("recorded");
    assert_eq!(late["replayed"], false);
    assert_eq!(late["command"]["outcome"], "executed");
}

#[test]
fn an_action_the_phone_did_not_register_or_a_queued_command_is_refused() {
    let relay = relay();
    let only_observe = Registration {
        capabilities: [ActionKind::ScreenObserve].into_iter().collect(),
        ..registration()
    };
    relay
        .register(DEV, PROFILE, only_observe, NOW)
        .expect("registered");
    relay
        .heartbeat(
            DEV,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Keep),
            NOW,
        )
        .expect("ready");
    assert_eq!(
        relay.enqueue(DEV, click("a"), NOW),
        Err(RelayError::Unsupported(ActionKind::ClickNode))
    );
    let queued = command_id(
        &relay
            .enqueue(DEV, Action::ScreenObserve, NOW)
            .expect("queued"),
    );
    assert_eq!(
        relay.report(
            DEV,
            PROFILE,
            &queued,
            report(Outcome::Executed, ScreenUpdate::Keep),
            NOW
        ),
        Err(RelayError::UnknownCommand),
        "a command not delivered yet is not the phone's to report"
    );
    assert_eq!(
        relay.enqueue(OTHER, Action::ScreenObserve, NOW),
        Err(RelayError::UnknownDevice)
    );
    assert_eq!(
        relay.heartbeat(
            OTHER,
            PROFILE,
            beat(DeviceState::Ready, ScreenUpdate::Keep),
            NOW
        ),
        Err(RelayError::NotRegistered)
    );
    // Paused: nothing is delivered, nothing queued.
    relay
        .heartbeat(
            DEV,
            PROFILE,
            beat(DeviceState::Paused, ScreenUpdate::Clear),
            NOW,
        )
        .expect("paused");
    assert_eq!(
        relay
            .poll(DEV, PROFILE, 4, Duration::ZERO, NOW)
            .expect("polled")["commands"],
        json!([])
    );
    assert_eq!(
        relay.enqueue(DEV, Action::ScreenObserve, NOW),
        Err(RelayError::DevicePaused)
    );
    assert_eq!(
        relay.screen(DEV, NOW).expect("screen")["screen"],
        Value::Null
    );
}

#[test]
fn every_android_gui_action_round_trips_and_malformed_ones_are_refused_without_echo() {
    let valid = [
        json!({ "action": "screen_observe" }),
        json!({ "action": "click_node", "node_id": "com.example:id/send" }),
        json!({ "action": "click_xy", "x": 0, "y": 65535 }),
        json!({ "action": "input_text", "node_id": "n1", "text": "héllo\nworld" }),
        json!({ "action": "scroll", "direction": "down" }),
        json!({ "action": "scroll", "direction": "left", "node_id": "list" }),
        json!({ "action": "global_action", "kind": "recents" }),
        json!({ "action": "launch_app", "package_name": "com.example.mail" }),
    ];
    for wire in valid {
        let action = Action::parse(&wire).unwrap_or_else(|e| panic!("{wire}: {e}"));
        assert_eq!(action.wire(false), wire);
    }
    assert_eq!(
        Action::parse(&json!({ "action": "scroll", "direction": "up" })),
        Ok(Action::Scroll {
            direction: Direction::Up,
            node_id: None
        })
    );
    assert_eq!(
        Action::parse(&json!({ "action": "global_action", "kind": "back" })),
        Ok(Action::GlobalAction {
            kind: GlobalKind::Back
        })
    );
    let secret = "SECRET-VALUE";
    let invalid = [
        json!("click_node"),
        json!({ "node_id": "n1" }),
        json!({ "action": "tap", "node_id": "n1" }),
        json!({ "action": "screen_observe", "extra": secret }),
        json!({ "action": "click_node" }),
        json!({ "action": "click_node", "node_id": "" }),
        json!({ "action": "click_node", "node_id": format!("{secret} with spaces") }),
        json!({ "action": "click_node", "node_id": "x".repeat(129) }),
        json!({ "action": "click_xy", "x": 65536, "y": 0 }),
        json!({ "action": "click_xy", "x": -1, "y": 0 }),
        json!({ "action": "click_xy", "x": 1.5, "y": 0 }),
        json!({ "action": "input_text", "node_id": "n1", "text": "x".repeat(2001) }),
        json!({ "action": "input_text", "node_id": "n1" }),
        json!({ "action": "scroll", "direction": "sideways" }),
        json!({ "action": "scroll", "direction": "up", "node_id": "" }),
        json!({ "action": "global_action", "kind": secret }),
        json!({ "action": "launch_app", "package_name": "nodots" }),
        json!({ "action": "launch_app", "package_name": format!("com.{secret}.9x") }),
    ];
    for wire in invalid {
        let error = Action::parse(&wire).expect_err(&wire.to_string());
        assert!(!error.contains(secret), "{wire}: {error}");
    }
    assert_eq!(
        Action::parse(
            &json!({ "action": "input_text", "node_id": "n1", "text": "é".repeat(2000) })
        )
        .map(|a| a.kind()),
        Ok(ActionKind::InputText),
        "the text is counted in code points, not bytes"
    );
}

#[test]
fn bodies_are_parsed_strictly() {
    let max = Limits::DEFAULT.max_screen_bytes;
    let ok = parse_registration(
        &object(
            &json!({ "app_version": "0.8.0", "capabilities": ["screen_observe", "click_node"] }),
        ),
        "Pixel",
    )
    .expect("a registration");
    assert_eq!(ok.label, "Pixel", "the label is the token's");
    assert_eq!(ok.capabilities.len(), 2);
    for refused in [
        json!({}),
        json!({ "capabilities": [] }),
        json!({ "capabilities": ["teleport"] }),
        json!({ "capabilities": ["click_node"], "device_id": OTHER }),
        json!({ "capabilities": ["click_node"], "app_version": "" }),
    ] {
        assert!(
            matches!(
                parse_registration(&object(&refused), "Pixel"),
                Err(RelayError::Invalid(_))
            ),
            "{refused}"
        );
    }
    assert_eq!(parse_poll(&Map::new()), Ok((1, Duration::ZERO)));
    assert_eq!(
        parse_poll(&object(&json!({ "max": 3, "wait_ms": 15_000 }))),
        Ok((3, Duration::from_secs(15)))
    );
    assert!(parse_poll(&object(&json!({ "max": 0 }))).is_err());
    assert!(parse_poll(&object(&json!({ "wait_ms": -1 }))).is_err());
    assert!(parse_heartbeat(&object(&json!({ "state": "on" })), max).is_err());
    assert!(parse_heartbeat(&object(&json!({ "state": "ready", "screen": [1] })), max).is_err());
    assert!(
        parse_heartbeat(
            &object(&json!({ "state": "ready", "active_package": "not a package" })),
            max
        )
        .is_err()
    );
    let cleared = parse_heartbeat(&object(&json!({ "state": "paused", "screen": null })), max)
        .expect("a heartbeat");
    assert_eq!(cleared.screen, ScreenUpdate::Clear);
    assert!(
        parse_report(&object(&json!({ "outcome": "expired" })), max).is_err(),
        "expired is the relay's word, never the phone's"
    );
    assert!(
        parse_report(
            &object(&json!({ "outcome": "executed", "message": "a\u{1b}[2J" })),
            max
        )
        .is_err()
    );
    assert!(
        parse_enqueue(&object(
            &json!({ "action": { "action": "screen_observe" } })
        ))
        .is_ok()
    );
    assert!(parse_enqueue(&object(&json!({ "action": "screen_observe" }))).is_err());
}

#[test]
fn routes_are_parsed_closed() {
    assert_eq!(parse_route("/api/devices"), Some(Route::List));
    assert_eq!(parse_route("/api/devices/register"), Some(Route::Register));
    assert_eq!(
        parse_route("/api/devices/heartbeat"),
        Some(Route::Heartbeat)
    );
    assert_eq!(parse_route("/api/devices/commands/poll"), Some(Route::Poll));
    assert_eq!(
        parse_route("/api/devices/commands/cmd_7/result"),
        Some(Route::Result {
            command_id: "cmd_7"
        })
    );
    assert_eq!(
        parse_route(&format!("/api/devices/{DEV}/commands")),
        Some(Route::Enqueue { device_id: DEV })
    );
    assert_eq!(
        parse_route(&format!("/api/devices/{DEV}/revoke")),
        Some(Route::Revoke { device_id: DEV })
    );
    assert_eq!(
        parse_route(&format!("/api/devices/{DEV}/screen")),
        Some(Route::Screen { device_id: DEV })
    );
    for none in [
        "/api/devices/",
        "/api/devicesx",
        "/api/devices/commands",
        "/api/devices/commands//result",
        "/api/devices/commands/cmd_7/result/x",
        "/api/devices//screen",
        "/api/devices/dev_0123456789abcdef",
        "/api/devices/dev_0123456789abcdef/other",
    ] {
        assert_eq!(parse_route(none), None, "{none}");
    }
}

// ---------------------------------------------------------------------------
// Through a real server: auth, status codes, no secret in any answer.
// ---------------------------------------------------------------------------

mod http {
    use std::io::{Read, Write};
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::super::super::device_auth::{DeviceAuthCache, TestDeviceStore};
    use super::super::super::transport::BoundServer;
    use super::super::super::{
        MAX_IN_FLIGHT, MAX_REQUEST_QUEUE, Shared, Slots, serve_requests_with_queue, server_hosts,
        stream,
    };
    use super::super::{Limits, MAX_BODY_BYTES, PROFILE_HEADER};

    const ADMIN: &str = "Bearer relay-admin-secret";

    /// A server with an admin token, over an in-memory device store.
    // The `serving` field is the thread running this `Serving` harness; the
    // name says what the handle is for.
    #[allow(clippy::struct_field_names)]
    struct Serving {
        server: Arc<BoundServer>,
        port: u16,
        serving: Option<std::thread::JoinHandle<()>>,
    }

    impl Serving {
        fn start() -> Self {
            let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
            let port = server.address().port();
            let shared = Arc::new(Shared {
                web: std::env::temp_dir(),
                token: Some("relay-admin-secret".to_string()),
                port: Some(port),
                hosts: server_hosts("127.0.0.1:0", port),
                open: Vec::new(),
                pools: Ok(None),
                agent_socket: None,
                local_open: false,
                herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
                device_cache: Arc::new(DeviceAuthCache::new()),
                test_devices: Some(Arc::new(TestDeviceStore::new())),
                peers: server.peers(),
            });
            let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
            let listening = Arc::clone(&server);
            let serving = std::thread::spawn(move || {
                let _ = serve_requests_with_queue(
                    &listening,
                    &shared,
                    MAX_IN_FLIGHT,
                    MAX_REQUEST_QUEUE,
                    &streams,
                );
            });
            Self {
                server,
                port,
                serving: Some(serving),
            }
        }

        /// One request: its status, its JSON body and the whole raw answer.
        fn call(
            &self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: &str,
        ) -> (u16, Value, String) {
            let mut client =
                std::net::TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
            let mut head = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: {}\r\n",
                self.port,
                body.len()
            );
            for (name, value) in headers {
                head.push_str(name);
                head.push_str(": ");
                head.push_str(value);
                head.push_str("\r\n");
            }
            head.push_str("\r\n");
            client.write_all(head.as_bytes()).expect("send head");
            // A server that refuses before it reads may close first.
            let _ = client.write_all(body.as_bytes());
            let mut raw = Vec::new();
            let _ = client.read_to_end(&mut raw);
            let raw = String::from_utf8_lossy(&raw).into_owned();
            let status = raw
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("a status line: {raw}"));
            let json = raw
                .split_once("\r\n\r\n")
                .and_then(|(_, body)| serde_json::from_str(body).ok())
                .unwrap_or(Value::Null);
            (status, json, raw)
        }

        /// A new device token of `role`: its id and its token.
        fn mint(&self, role: &str) -> (String, String) {
            let body =
                json!({ "label": "Pixel 9", "role": role, "set_cookie": false, "mint_new": true });
            let (status, answer, raw) = self.call(
                "POST",
                "/api/auth/device/bind",
                &[
                    ("Authorization", ADMIN),
                    ("Content-Type", "application/json"),
                ],
                &body.to_string(),
            );
            assert_eq!(status, 201, "{raw}");
            (
                answer["device"]["id"].as_str().expect("id").to_string(),
                answer["token"].as_str().expect("token").to_string(),
            )
        }
    }

    impl Drop for Serving {
        fn drop(&mut self) {
            self.server.unblock();
            if let Some(serving) = self.serving.take() {
                let _ = serving.join();
            }
        }
    }

    const JSON: (&str, &str) = ("Content-Type", "application/json");

    fn register_body() -> String {
        json!({ "app_version": "0.8.0", "capabilities": ["screen_observe", "click_node"] })
            .to_string()
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn device_calls_fail_closed_and_a_revoked_token_ends_the_session() {
        let serving = Serving::start();
        let (id, token) = serving.mint("operator");
        let (_, viewer) = serving.mint("viewer");
        let bearer = format!("Bearer {token}");
        let profile = (PROFILE_HEADER, "profile-home");
        let mut answers = Vec::new();

        // No credential, a forged one: 401, and the forged secret is not said back.
        let (status, _, raw) =
            serving.call("POST", "/api/devices/register", &[JSON], &register_body());
        assert_eq!(status, 401, "{raw}");
        let forged = format!("Bearer sd1.{id}.forgedsecretforgedsecretforgedsecret0");
        let (status, _, raw) = serving.call(
            "POST",
            "/api/devices/heartbeat",
            &[("Authorization", forged.as_str()), profile, JSON],
            r#"{"state":"ready"}"#,
        );
        assert_eq!(status, 401, "{raw}");
        assert!(!raw.contains("forgedsecret"), "{raw}");

        // Not a device's own operator token: 403.
        for credential in [ADMIN.to_string(), format!("Bearer {viewer}")] {
            let (status, body, raw) = serving.call(
                "POST",
                "/api/devices/register",
                &[("Authorization", credential.as_str()), profile, JSON],
                &register_body(),
            );
            assert_eq!(status, 403, "{raw}");
            assert_eq!(body["error"], "device_token_required");
            answers.push(raw);
        }
        let (status, body, raw) = serving.call(
            "GET",
            "/api/devices",
            &[("Authorization", format!("Bearer {viewer}").as_str())],
            "",
        );
        assert_eq!(status, 403, "{raw}");
        assert_eq!(body["error"], "operator_required");

        // No profile: 400.
        let (status, _, raw) = serving.call(
            "POST",
            "/api/devices/register",
            &[("Authorization", bearer.as_str()), JSON],
            &register_body(),
        );
        assert_eq!(status, 400, "{raw}");
        answers.push(raw);

        let (status, body, raw) = serving.call(
            "POST",
            "/api/devices/register",
            &[("Authorization", bearer.as_str()), profile, JSON],
            &register_body(),
        );
        assert_eq!(status, 201, "{raw}");
        assert_eq!(
            body["device_id"],
            id.as_str(),
            "the id is the token's, never the body's"
        );
        answers.push(raw);

        // The token revoked: the very next call is refused (no cache), and
        // the relay session is over.
        let (status, _, raw) = serving.call(
            "POST",
            &format!("/api/auth/devices/{id}/revoke"),
            &[("Authorization", ADMIN), JSON],
            "{}",
        );
        assert_eq!(status, 200, "{raw}");
        let (status, _, raw) = serving.call(
            "POST",
            "/api/devices/heartbeat",
            &[("Authorization", bearer.as_str()), profile, JSON],
            r#"{"state":"ready"}"#,
        );
        assert_eq!(status, 401, "{raw}");
        answers.push(raw);
        let (status, body, raw) = serving.call(
            "GET",
            &format!("/api/devices/{id}/screen"),
            &[("Authorization", ADMIN)],
            "",
        );
        assert_eq!(status, 410, "{raw}");
        assert_eq!(body["reason"], "token_revoked");

        let secret = token.rsplit('.').next().expect("the secret part");
        for raw in &answers {
            assert!(!raw.contains(secret), "the token is never said back: {raw}");
            assert!(!raw.contains("profile-home"), "nor the profile: {raw}");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn the_relay_round_trips_over_http_and_a_profile_mismatch_ends_it() {
        let serving = Serving::start();
        let (id, token) = serving.mint("operator");
        let bearer = format!("Bearer {token}");
        let home = (PROFILE_HEADER, "profile-home");
        let work = (PROFILE_HEADER, "profile-work");
        let device = |path: &str, profile: (&str, &str), body: &str| {
            serving.call(
                "POST",
                path,
                &[("Authorization", bearer.as_str()), profile, JSON],
                body,
            )
        };
        let mut answers = Vec::new();

        let (status, _, raw) = device("/api/devices/register", home, &register_body());
        assert_eq!(status, 201, "{raw}");
        let tree = json!({ "id": "root", "children": [{ "id": "send" }] });
        let (status, body, raw) = device(
            "/api/devices/heartbeat",
            home,
            &json!({ "state": "ready", "active_package": "com.example.mail", "screen": tree })
                .to_string(),
        );
        assert_eq!(status, 200, "{raw}");
        assert_eq!(body["state"], "ready");

        // The operator queues a click; the phone polls it, acts, reports.
        let (status, body, raw) = serving.call(
            "POST",
            &format!("/api/devices/{id}/commands"),
            &[("Authorization", ADMIN), JSON],
            &json!({ "action": { "action": "click_node", "node_id": "send" } }).to_string(),
        );
        assert_eq!(status, 202, "{raw}");
        let command = body["command"]["command_id"]
            .as_str()
            .expect("id")
            .to_string();
        let (status, body, raw) = device(
            "/api/devices/commands/poll",
            home,
            &json!({ "max": 4, "wait_ms": 1000 }).to_string(),
        );
        assert_eq!(status, 200, "{raw}");
        assert_eq!(body["commands"][0]["command_id"], command.as_str());
        assert_eq!(
            body["commands"][0]["action"],
            json!({ "action": "click_node", "node_id": "send" })
        );
        let after = json!({ "id": "root", "children": [] });
        let (status, body, raw) = device(
            &format!("/api/devices/commands/{command}/result"),
            home,
            &json!({ "outcome": "executed", "screen": after }).to_string(),
        );
        assert_eq!(status, 200, "{raw}");
        assert_eq!(body["command"]["status"], "finished");
        let (status, body, raw) = serving.call(
            "GET",
            &format!("/api/devices/{id}/screen"),
            &[("Authorization", ADMIN)],
            "",
        );
        assert_eq!(status, 200, "{raw}");
        assert_eq!(body["screen"], after);
        assert!(raw.contains("Cache-Control: no-store"), "{raw}");
        let (status, body, _) =
            serving.call("GET", "/api/devices", &[("Authorization", ADMIN)], "");
        assert_eq!(status, 200);
        assert!(
            body["devices"]
                .as_array()
                .expect("devices")
                .iter()
                .any(|row| row["device_id"] == id.as_str() && row["session"] == "live")
        );

        // Wrong method, wrong type, too big, unknown device.
        let (status, _, _) = serving.call(
            "GET",
            "/api/devices/register",
            &[("Authorization", bearer.as_str())],
            "",
        );
        assert_eq!(status, 405);
        let (status, _, raw) = serving.call(
            "POST",
            "/api/devices/heartbeat",
            &[
                ("Authorization", bearer.as_str()),
                home,
                ("Content-Type", "text/plain"),
            ],
            r#"{"state":"ready"}"#,
        );
        assert_eq!(status, 415, "{raw}");
        // A screen past its limit, in a body the server reads whole.
        let screen = Limits::DEFAULT.max_screen_bytes + 1024;
        assert!(screen + 64 < MAX_BODY_BYTES);
        let big = json!({ "state": "ready", "screen": { "t": "x".repeat(screen) } }).to_string();
        let (status, body, _) = device("/api/devices/heartbeat", home, &big);
        assert_eq!(status, 413);
        assert_eq!(body["error"], "payload_too_large");
        let (status, _, _) = serving.call(
            "POST",
            "/api/devices/dev_ffffffffffffffff/commands",
            &[("Authorization", ADMIN), JSON],
            &json!({ "action": { "action": "screen_observe" } }).to_string(),
        );
        assert_eq!(status, 404);

        // Another profile: 409 and the session is over; 410 after.
        let (status, body, raw) = device("/api/devices/heartbeat", work, r#"{"state":"ready"}"#);
        assert_eq!(status, 409, "{raw}");
        assert_eq!(body["error"], "profile_mismatch");
        answers.push(raw);
        let (status, body, raw) = device("/api/devices/commands/poll", home, "");
        assert_eq!(status, 410, "{raw}");
        assert_eq!(body["reason"], "profile_mismatch");
        answers.push(raw);
        let (status, body, _) = serving.call(
            "GET",
            &format!("/api/devices/{id}/screen"),
            &[("Authorization", ADMIN)],
            "",
        );
        assert_eq!(status, 410);
        assert!(body.get("screen").is_none(), "the screen is gone");

        // Registered anew, then the phone revokes its own session.
        let (status, _, _) = device("/api/devices/register", home, &register_body());
        assert_eq!(status, 201);
        let (status, body, raw) = serving.call(
            "POST",
            &format!("/api/devices/{id}/revoke"),
            &[("Authorization", bearer.as_str())],
            "",
        );
        assert_eq!(status, 200, "{raw}");
        assert_eq!(body["reason"], "revoked");
        let (status, body, _) = device("/api/devices/commands/poll", home, "");
        assert_eq!(status, 410);
        assert_eq!(body["reason"], "revoked");

        let secret = token.rsplit('.').next().expect("the secret part");
        for raw in &answers {
            assert!(!raw.contains(secret), "{raw}");
            assert!(
                !raw.contains("profile-home") && !raw.contains("profile-work"),
                "{raw}"
            );
        }
    }
}
