use crate::serve::push_events::{TerminalKind, card_context, classify};
use serde_json::json;

#[test]
fn classify_terminal_and_decision_records() {
    assert_eq!(classify("control.recorded", "s", &json!({"type":"task.landed","id":1})), Some(TerminalKind::Delivered {}));
    assert_eq!(classify("control.recorded", "s", &json!({"type":"task.reported","id":1})), Some(TerminalKind::Delivered {}));
    assert_eq!(classify("control.recorded", "s", &json!({"type":"task.aborted","id":1})), Some(TerminalKind::Failed {}));
    assert_eq!(classify("control.recorded", "s", &json!({"type":"mission.halted","id":7})), Some(TerminalKind::NeedsDecision {}));
    assert_eq!(classify("control.recorded", "s", &json!({"type":"mission.closed","id":7,"state":"dropped"})), Some(TerminalKind::Failed {}));
    assert_eq!(classify("control.recorded", "s", &json!({"type":"alert.fired","kind":"owner_request_waiting"})), Some(TerminalKind::NeedsDecision {}));
    assert_eq!(classify("observation.recorded", "s1", &json!({"attention":true,"attention_reason":"permission"})), Some(TerminalKind::NeedsDecision {}));
    assert_eq!(classify("observation.recorded", "s1", &json!({"attention":false,"attention_reason":"permission"})), None);
    assert_eq!(classify("control.recorded", "s", &json!({"type":"task.assigned","id":1})), None);
}

#[test]
fn card_payload_links_canonical_routes_and_dedupes_decisions() {
    let (title, link, task, mission, _sid, dedupe) = card_context(
        42, "control.recorded", "", &json!({"type":"task.landed","id":12}), Some(7),
    );
    assert!(title.contains("12"));
    assert!(link.contains("task=12") && link.contains("mission=7"));
    assert_eq!(task, Some(12));
    assert_eq!(mission, Some(7));
    assert_eq!(dedupe, "evt:42");
    let (_, link, _, mission, _, _) = card_context(
        43, "control.recorded", "", &json!({"type":"mission.halted","id":7}), None,
    );
    assert_eq!(link, "/#/inbox/halted:7");
    assert_eq!(mission, Some(7));
    let (_, link, _, _, sid, dedupe) = card_context(
        44, "observation.recorded", "session_x", &json!({"fingerprint":"fp1"}), None,
    );
    assert!(link.contains("session=session_x"));
    assert_eq!(sid.as_deref(), Some("session_x"));
    assert_eq!(dedupe, "obs:session_x:fp1");
}
