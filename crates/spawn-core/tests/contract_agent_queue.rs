//! Wave S3-1 consolidated black-box matrix for the agent communication
//! queue's closed enums, validation boundaries, audit allowlist and the
//! redacted summary projection.

use spawn_core::agent_queue::{
    AgentQueueDispatchRequest, AgentQueueMode, AgentQueueStatus, queue_body_sha256,
    redacted_queue_summary, validate_complete_audit_action, validate_dispatch_request,
    validate_queue_key, validate_queue_text,
};

// ---------------------------------------------------------------------------
// Closed delivery mode
// ---------------------------------------------------------------------------

#[test]
fn queue_mode_wire_table() {
    let rows: &[(AgentQueueMode, &str)] = &[
        (AgentQueueMode::Auto, "auto"),
        (AgentQueueMode::Steer, "steer"),
        (AgentQueueMode::Queue, "queue"),
        (AgentQueueMode::Interrupt, "interrupt"),
    ];
    assert_eq!(AgentQueueMode::ALL.len(), 4);
    for (mode, wire) in rows {
        assert_eq!(mode.as_str(), *wire);
        assert_eq!(AgentQueueMode::parse(wire).unwrap(), *mode);
        assert_eq!(format!("{mode}"), *wire);
    }
    // Parsing trims surrounding whitespace.
    assert_eq!(
        AgentQueueMode::parse("  steer ").unwrap(),
        AgentQueueMode::Steer
    );
    // Every other spelling is rejected (case-sensitive, no aliases).
    for bad in ["AUTO", "Auto", "immediate", "pending", "unknown", "steerx"] {
        assert!(AgentQueueMode::parse(bad).is_err(), "should reject {bad:?}");
    }
    assert!(AgentQueueMode::parse("").is_err());
}

// ---------------------------------------------------------------------------
// Closed lifecycle status
// ---------------------------------------------------------------------------

#[test]
fn queue_status_wire_and_open_table() {
    let rows: &[(AgentQueueStatus, &str, bool)] = &[
        (AgentQueueStatus::Queued, "queued", true),
        (AgentQueueStatus::Delivering, "delivering", true),
        (AgentQueueStatus::Delivered, "delivered", false),
        (AgentQueueStatus::Cancelled, "cancelled", false),
        (AgentQueueStatus::Failed, "failed", false),
    ];
    for (status, wire, open) in rows {
        assert_eq!(status.as_str(), *wire);
        assert_eq!(AgentQueueStatus::parse(wire).unwrap(), *status);
        assert_eq!(status.is_open(), *open);
    }
    assert_eq!(
        AgentQueueStatus::parse(" delivering ").unwrap(),
        AgentQueueStatus::Delivering
    );
    for bad in ["pending", "done", "running", "QUEUED", ""] {
        assert!(
            AgentQueueStatus::parse(bad).is_err(),
            "should reject {bad:?}"
        );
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
        let back: AgentQueueStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, status);
    }
}

// ---------------------------------------------------------------------------
// Text and key validation boundaries
// ---------------------------------------------------------------------------

#[test]
fn queue_text_blank_and_length_boundaries() {
    // Non-empty required unless allow_empty.
    assert!(validate_queue_text("hello", false).is_ok());
    assert!(validate_queue_text("   \n\t", false).is_err());
    assert!(validate_queue_text("", false).is_err());
    assert!(validate_queue_text("", true).is_ok());
    assert!(validate_queue_text("   ", true).is_ok());

    // 8192-byte cap is inclusive; 8193 rejected.
    assert!(validate_queue_text(&"a".repeat(8192), false).is_ok());
    assert!(validate_queue_text(&"a".repeat(8193), false).is_err());
    // Multibyte UTF-8 counts bytes, not chars.
    assert!(validate_queue_text(&"é".repeat(4096), false).is_ok()); // 8192 bytes
    assert!(validate_queue_text(&"é".repeat(4097), false).is_err());
}

#[test]
fn queue_text_allows_tab_line_ends_but_no_other_controls() {
    assert!(validate_queue_text("line1\nline2\ttab\r\n", false).is_ok());
    for control in ['\x00', '\x01', '\x07', '\x1b', '\x7f'] {
        let text = format!("bad{control}text");
        assert!(
            validate_queue_text(&text, false).is_err(),
            "control {control:?}"
        );
    }
}

#[test]
fn queue_key_boundaries_and_controls() {
    assert!(validate_queue_key("k").is_ok());
    assert!(validate_queue_key(&"k".repeat(240)).is_ok());
    assert!(validate_queue_key(&"k".repeat(241)).is_err());
    assert!(validate_queue_key("").is_err());
    assert!(validate_queue_key("has\nnewline").is_err());
    assert!(validate_queue_key("has\x00nul").is_err());
}

// ---------------------------------------------------------------------------
// Dispatch request cross-field rules
// ---------------------------------------------------------------------------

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
    // Normal modes need non-blank text.
    assert!(validate_dispatch_request(&req(AgentQueueMode::Auto, Some("hi"), false)).is_ok());
    assert!(validate_dispatch_request(&req(AgentQueueMode::Steer, Some("hi"), false)).is_ok());
    assert!(validate_dispatch_request(&req(AgentQueueMode::Queue, Some("hi"), false)).is_ok());
    assert!(validate_dispatch_request(&req(AgentQueueMode::Auto, None, false)).is_err());
    assert!(validate_dispatch_request(&req(AgentQueueMode::Auto, Some("   "), false)).is_err());

    // Interrupt may carry empty text and normalizes to an empty string.
    let normalized =
        validate_dispatch_request(&req(AgentQueueMode::Interrupt, None, false)).unwrap();
    assert_eq!(normalized, "");
    let normalized =
        validate_dispatch_request(&req(AgentQueueMode::Interrupt, Some("stop"), false)).unwrap();
    assert_eq!(normalized, "stop");

    // Queue mode rejects force.
    assert!(validate_dispatch_request(&req(AgentQueueMode::Queue, Some("x"), true)).is_err());
    // Force is allowed for auto/steer/interrupt without a guard.
    assert!(validate_dispatch_request(&req(AgentQueueMode::Auto, Some("x"), true)).is_ok());
    assert!(validate_dispatch_request(&req(AgentQueueMode::Interrupt, None, true)).is_ok());
}

#[test]
fn dispatch_request_validates_key_when_present() {
    let mut r = req(AgentQueueMode::Auto, Some("x"), false);
    r.key = Some(String::new());
    assert!(validate_dispatch_request(&r).is_err());
    r.key = Some("ok-key".to_string());
    assert!(validate_dispatch_request(&r).is_ok());
}

// ---------------------------------------------------------------------------
// Completion audit allowlist
// ---------------------------------------------------------------------------

#[test]
fn complete_audit_action_allowlists_are_closed() {
    for action in ["delivered", "steered", "interrupted"] {
        assert!(validate_complete_audit_action(true, action).is_ok());
        // These are not valid *failure* actions.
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

// ---------------------------------------------------------------------------
// Body digest and redacted summary
// ---------------------------------------------------------------------------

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
    // Known SHA-256 of empty string.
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
    assert!(summary.contains("[redacted]"));
    assert!(!summary.contains("ghp_0123"));

    let long = "a".repeat(1000);
    let summary = redacted_queue_summary(&long).unwrap();
    assert!(
        summary.chars().count() <= 256,
        "summary capped at 256 chars"
    );
}
