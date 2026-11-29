#![cfg(test)]

use super::super::news::{News, news_items};
use super::super::work::Work;
use serde_json::json;

/// Audit #9: a human command is news once it finished, with what it
/// did: one that failed told the worker nothing, and says so.
#[test]
fn a_human_command_that_failed_is_not_reported_as_said() {
    let news: News = serde_json::from_value(json!({
        "human": [
            {"command_id": 40, "session_id": "session_worker_x_7", "action": "input",
             "text": "use eu", "succeeded": false,
             "error": "pane state Busy does not accept input"},
            {"command_id": 41, "session_id": "session_worker_x_7", "action": "stop",
             "text": "stop", "succeeded": false, "error": "kill-session refused"},
            {"command_id": 42, "session_id": "session_worker_x_7", "action": "input",
             "text": "use us", "succeeded": true},
        ],
    }))
    .expect("the shape mission_news returns");
    let lines: Vec<String> = news_items(
        &Work {
            news,
            ..Work::default()
        },
        &[],
    )
    .into_iter()
    .map(|item| item.line)
    .collect();
    assert_eq!(
        lines,
        [
            "a human's message could not be delivered (pane state Busy does not accept \
             input): use eu",
            "a human's `stop` failed (kill-session refused)",
            "a human told it: use us",
        ]
    );
}
