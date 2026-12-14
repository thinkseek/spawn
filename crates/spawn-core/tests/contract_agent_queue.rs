//! Black-box matrix for agent queue enums, validation boundaries, audit allowlist, and redacted summaries.

use spawn_core::agent_queue::{
    AgentQueueDispatchRequest, AgentQueueMode, AgentQueueStatus, queue_body_sha256,
    redacted_queue_summary, validate_complete_audit_action, validate_dispatch_request,
    validate_queue_key, validate_queue_text,
};

#[test]
fn queue_mode_wire_table() {
    assert_eq!(AgentQueueMode::ALL.len(), 4);
    for (mode, wire) in [
        (AgentQueueMode::Auto, "auto"),
        (AgentQueueMode::Steer, "steer"),
        (AgentQueueMode::Queue, "queue"),
        (AgentQueueMode::Interrupt, "interrupt"),
    ] {
        assert_eq!(mode.as_str(), wire);
        assert_eq!(AgentQueueMode::parse(wire).unwrap(), mode);
        assert_eq!(format!("{mode}"), wire);
    }
    assert_eq!(
        AgentQueueMode::parse("  steer ").unwrap(),
        AgentQueueMode::Steer
    );
    for bad in [
        "AUTO",
        "Auto",
        "immediate",
        "pending",
        "unknown",
        "steerx",
        "",
    ] {
        assert!(AgentQueueMode::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn queue_status_wire_and_open_table() {
    for (status, wire, open) in [
        (AgentQueueStatus::Queued, "queued", true),
        (AgentQueueStatus::Delivering, "delivering", true),
        (AgentQueueStatus::Delivered, "delivered", false),
        (AgentQueueStatus::Cancelled, "cancelled", false),
        (AgentQueueStatus::Failed, "failed", false),
    ] {
        assert_eq!(status.as_str(), wire);
        assert_eq!(AgentQueueStatus::parse(wire).unwrap(), status);
        assert_eq!(status.is_open(), open);
    }
    assert_eq!(
        AgentQueueStatus::parse(" delivering ").unwrap(),
        AgentQueueStatus::Delivering
    );
    for bad in ["pending", "done", "running", "QUEUED", ""] {
        assert!(AgentQueueStatus::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn queue_status_json_uses_snake_case_wire_names() {
    for status in [
        AgentQueueStatus::Queued,
        AgentQueueStatus::Delivering,
        AgentQueueStatus::Delivered,
        AgentQueueStatus::Cancelled,
        AgentQueueStatus::Failed,
    ] {
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{}\"", status.as_str()));
        assert_eq!(
            serde_json::from_str::<AgentQueueStatus>(&json).unwrap(),
            status
        );
    }
}

#[test]
fn queue_text_blank_and_length_boundaries() {
    assert!(validate_queue_text("hello", false).is_ok());
    assert!(validate_queue_text("   \n\t", false).is_err());
    assert!(validate_queue_text("", false).is_err());
    assert!(validate_queue_text("", true).is_ok());
    assert!(validate_queue_text("   ", true).is_ok());
    assert!(validate_queue_text(&"a".repeat(8192), false).is_ok());
    assert!(validate_queue_text(&"a".repeat(8193), false).is_err());
    assert!(validate_queue_text(&"é".repeat(4096), false).is_ok());
    assert!(validate_queue_text(&"é".repeat(4097), false).is_err());
}

#[test]
fn queue_text_allows_tab_line_ends_but_no_other_controls() {
    assert!(validate_queue_text("line1\nline2\ttab\r\n", false).is_ok());
    for control in ['\x00', '\x01', '\x07', '\x1b', '\x7f'] {
        assert!(validate_queue_text(&format!("bad{control}text"), false).is_err());
    }
}

#[test]
fn queue_key_boundaries_and_controls() {
    assert!(validate_queue_key("k").is_ok());
    assert!(validate_queue_key(&"k".repeat(240)).is_ok());
    for bad in [
        String::new(),
        "k".repeat(241),
        "has\nnewline".into(),
        "has\x00nul".into(),
    ] {
        assert!(validate_queue_key(&bad).is_err());
    }
}

fn req(mode: AgentQueueMode, text: Option<&str>, force: bool) -> AgentQueueDispatchRequest {
    AgentQueueDispatchRequest {
        mode,
        text: text.map(str::to_string),
        key: None,
        expected_guard: None,
        force,
    }
}

#[test]
fn dispatch_request_normalizes_text_and_rules() {
    use AgentQueueMode::*;
    for (m, t, f, ok) in [
        (Auto, Some("hi"), false, true),
        (Steer, Some("hi"), false, true),
        (Queue, Some("hi"), false, true),
        (Auto, None, false, false),
        (Auto, Some("   "), false, false),
        (Queue, Some("x"), true, false),
        (Auto, Some("x"), true, true),
        (Interrupt, None, true, true),
    ] {
        assert_eq!(validate_dispatch_request(&req(m, t, f)).is_ok(), ok);
    }
    assert_eq!(
        validate_dispatch_request(&req(Interrupt, None, false)).unwrap(),
        ""
    );
    assert_eq!(
        validate_dispatch_request(&req(Interrupt, Some("stop"), false)).unwrap(),
        "stop"
    );
}

#[test]
fn dispatch_request_validates_key_when_present() {
    let mut r = req(AgentQueueMode::Auto, Some("x"), false);
    r.key = Some(String::new());
    assert!(validate_dispatch_request(&r).is_err());
    r.key = Some("ok-key".to_string());
    assert!(validate_dispatch_request(&r).is_ok());
}

#[test]
fn complete_audit_action_allowlists_are_closed() {
    for action in ["delivered", "steered", "interrupted"] {
        assert!(validate_complete_audit_action(true, action).is_ok());
        assert!(validate_complete_audit_action(false, action).is_err());
    }
    for action in ["failed", "lease_expired"] {
        assert!(validate_complete_audit_action(false, action).is_ok());
        assert!(validate_complete_audit_action(true, action).is_err());
    }
    for bad in ["", "deliver", "ok", "DELIVERED", "succeeded", "unknown"] {
        assert!(validate_complete_audit_action(true, bad).is_err());
        assert!(validate_complete_audit_action(false, bad).is_err());
    }
}

#[test]
fn queue_body_sha256_is_64_lower_hex_and_stable() {
    let d1 = queue_body_sha256("hello");
    assert_eq!(d1.len(), 64);
    assert!(
        d1.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(d1, queue_body_sha256("hello"));
    assert_ne!(d1, queue_body_sha256("hellp"));
    assert_eq!(
        queue_body_sha256(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn redacted_summary_hides_secrets_and_bounds_length() {
    assert_eq!(redacted_queue_summary("   "), None);
    assert_eq!(redacted_queue_summary(""), None);
    let summary = redacted_queue_summary("token ghp_0123456789abcdefABCDEF0123").unwrap();
    assert!(summary.contains("[redacted]") && !summary.contains("ghp_0123"));
    assert!(
        redacted_queue_summary(&"a".repeat(1000))
            .unwrap()
            .chars()
            .count()
            <= 256
    );
}
