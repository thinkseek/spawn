use serde_json::json;

use super::handoff_goal;

#[test]
fn handoff_goal_preserves_initial_prompt_with_legacy_prompt_fallback() {
    assert_eq!(
        handoff_goal(
            &json!({"initial_prompt": "Fix the flaky test", "prompt": "stale legacy text"}),
            Some("checkpoint summary"),
        ),
        "Fix the flaky test"
    );
    assert_eq!(
        handoff_goal(
            &json!({"initial_prompt": "  ", "prompt": "Legacy prompt"}),
            Some("checkpoint summary"),
        ),
        "Legacy prompt"
    );
    assert_eq!(
        handoff_goal(&json!({"prompt": ""}), Some("checkpoint summary")),
        "checkpoint summary"
    );
    assert_eq!(
        handoff_goal(&json!({}), None),
        "Continue verified task from confirmed workspace checkpoint"
    );
}
