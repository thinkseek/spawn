#![cfg(test)]
//! A Claude Code line's model usage and the engine version it names.

use crate::event::EventKind;
use crate::ingest::{claude_usage, claude_version};

#[test]
fn an_assistant_messages_usage_is_one_event_per_message_and_usage() {
    let line = |block: &str, output: u64| {
        format!(
            r#"{{"type":"assistant","uuid":"{block}","timestamp":"2026-11-04T05:46:12.345Z","message":{{"id":"msg_1","model":"claude-opus-5-5","content":[{{"type":"text","text":"{block}"}}],"usage":{{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":{output}}}}}}}"#
        )
    };
    let first = claude_usage(&line("a", 5)).expect("a usage");
    assert_eq!(
        first.kind,
        EventKind::ModelUsage {
            message_id: "msg_1".into(),
            model: "claude-opus-5-5".into(),
            at_ms: 1_793_771_172_345,
            input_tokens: 10,
            output_tokens: 5,
            cache_write_tokens: 20,
            cache_read_tokens: 30,
        }
    );
    // The second content block repeats the message: the same key, so
    // the log appends it once.
    let second = claude_usage(&line("b", 5)).expect("a usage");
    assert_eq!(first.source_event_id, second.source_event_id);
    // A later line whose usage grew is another event of the message.
    let grown = claude_usage(&line("c", 9)).expect("a usage");
    assert_ne!(first.source_event_id, grown.source_event_id);
    // No usage, no id, no time, all zeros, another type: nothing.
    for other in [
        r#"{"type":"assistant","timestamp":"2026-11-04T05:46:12Z","message":{"id":"m","content":[]}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-04T05:46:12Z","message":{"usage":{"input_tokens":1}}}"#,
        r#"{"type":"assistant","message":{"id":"m","usage":{"input_tokens":1}}}"#,
        r#"{"type":"assistant","timestamp":"2026-11-04T05:46:12Z","message":{"id":"m","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}"#,
        r#"{"type":"user","timestamp":"2026-11-04T05:46:12Z","message":{"id":"m","usage":{"input_tokens":1}}}"#,
        "not json \"usage\"",
    ] {
        assert_eq!(claude_usage(other), None, "{other}");
    }
    // No model named: counted under `unknown`.
    let unnamed = claude_usage(
        r#"{"type":"assistant","timestamp":"2026-11-04T05:46:12Z","message":{"id":"m","usage":{"output_tokens":3}}}"#,
    )
    .expect("a usage");
    assert!(matches!(unnamed.kind, EventKind::ModelUsage { ref model, .. } if model == "unknown"));
}

#[test]
fn a_line_names_the_engine_version_it_was_written_by() {
    let line = r#"{"type":"user","uuid":"u1","timestamp":"2026-11-04T05:46:12.345Z","version":"2.1.318","message":{"content":"x"}}"#;
    assert_eq!(claude_version(line).as_deref(), Some("2.1.318"));
    assert_eq!(claude_version(r#"{"type":"mode","version":""}"#), None);
    assert_eq!(claude_version(r#"{"type":"mode"}"#), None);
    assert_eq!(claude_version("not json"), None);
}
