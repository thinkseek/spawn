//! Black-box matrix for agent queue enums, validation boundaries, audit allowlist, and redacted summaries.

use spawn_core::agent_queue::{
    AgentQueueDispatchRequest, AgentQueueMode, AgentQueueStatus, queue_body_sha256,
    redacted_queue_summary, validate_complete_audit_action, validate_dispatch_request,
    validate_queue_key, validate_queue_text,
};

#[test]
fn queue_enums_and_text_key_validation() {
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
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{wire}\""));
        assert_eq!(
            serde_json::from_str::<AgentQueueStatus>(&json).unwrap(),
            status
        );
    }
    assert_eq!(
        AgentQueueStatus::parse(" delivering ").unwrap(),
        AgentQueueStatus::Delivering
    );
    for bad in ["pending", "done", "running", "QUEUED", ""] {
        assert!(AgentQueueStatus::parse(bad).is_err(), "{bad:?}");
    }

    let ok_8192 = "a".repeat(8192);
    let bad_8193 = "a".repeat(8193);
    let ok_utf8 = "é".repeat(4096);
    let bad_utf8 = "é".repeat(4097);
    for (text, allow_empty, ok) in [
        ("hello", false, true),
        ("   \n\t", false, false),
        ("", false, false),
        ("", true, true),
        ("   ", true, true),
        (ok_8192.as_str(), false, true),
        (bad_8193.as_str(), false, false),
        (ok_utf8.as_str(), false, true),
        (bad_utf8.as_str(), false, false),
        ("line1\nline2\ttab\r\n", false, true),
    ] {
        assert_eq!(validate_queue_text(text, allow_empty).is_ok(), ok);
    }
    for control in ['\x00', '\x01', '\x07', '\x1b', '\x7f'] {
        assert!(validate_queue_text(&format!("bad{control}text"), false).is_err());
    }
    assert!(validate_queue_key("k").is_ok() && validate_queue_key(&"k".repeat(240)).is_ok());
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
fn dispatch_audit_digest_and_redaction_contract() {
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
    let mut r = req(Auto, Some("x"), false);
    r.key = Some(String::new());
    assert!(validate_dispatch_request(&r).is_err());
    r.key = Some("ok-key".to_string());
    assert!(validate_dispatch_request(&r).is_ok());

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

    assert_eq!(
        (redacted_queue_summary("   "), redacted_queue_summary("")),
        (None, None)
    );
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
