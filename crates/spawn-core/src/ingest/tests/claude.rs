#![cfg(test)]
//! A Claude Code transcript's turns, prompts, tools and the lines that
//! give nothing.

use super::kinds;
use crate::event::EventKind;
use crate::ingest::claude_line;

const AT: &str = r#""timestamp":"2026-11-04T05:46:12.345Z""#;

#[test]
fn a_prompt_with_markers_takes_each_message_by_its_line_and_id() {
    let prompt = format!(
        r#"{{"type":"user","uuid":"u1",{AT},"message":{{"role":"user","content":"notice\n\nfix it\n\n[spawn message #12]"}}}}"#
    );
    assert_eq!(
        kinds(&prompt),
        vec![
            ("message.received".into(), Some("u1".into())),
            ("message.taken".into(), Some("u1:taken:12".into())),
        ]
    );
    assert_eq!(
        claude_line(&prompt)[1].kind,
        EventKind::MessageTaken {
            command_id: crate::id::CommandId(12)
        }
    );
    // Two inputs in one prompt: both taken, each once.
    let two = format!(
        r#"{{"type":"user","uuid":"u2",{AT},"message":{{"content":[{{"type":"text","text":"a\n\n[spawn message #3]"}},{{"type":"text","text":"b\n\n[spawn message #4]"}}]}}}}"#
    );
    assert_eq!(
        kinds(&two),
        vec![
            ("message.received".into(), Some("u2".into())),
            ("message.taken".into(), Some("u2:taken:3".into())),
            ("message.taken".into(), Some("u2:taken:4".into())),
        ]
    );
    // A tool result that quotes a marker took nothing.
    let quoted = format!(
        r#"{{"type":"user","uuid":"u3",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"[spawn message #12]"}}]}}}}"#
    );
    assert_eq!(
        kinds(&quoted),
        vec![("tool.completed".into(), Some("toolu_1:completed".into()))]
    );
}

/// Objective 214 (GitHub #66): an input typed while the agent works is
/// given to it at its next step and written only as a `queued_command`
/// attachment of mode `prompt`: it takes its markers (a string or text
/// blocks) as a user line does, and starts no turn. A `queued_command`
/// of another mode (a job's notification) takes nothing, even quoting a
/// marker, and still ends its jobs; a sub-agent's takes nothing.
#[test]
fn an_input_given_mid_turn_takes_its_message_and_starts_no_turn() {
    let queued = r#"{"parentUuid":"d5","isSidechain":false,"attachment":{"type":"queued_command","commandMode":"prompt","prompt":"look at the gate log\n\n[spawn message #41]"},"type":"attachment","uuid":"q1","timestamp":"2026-11-17T10:00:00.000Z","version":"2.1.325"}"#;
    assert_eq!(
        kinds(queued),
        vec![("message.taken".into(), Some("q1:taken:41".into()))]
    );
    assert_eq!(
        claude_line(queued)[0].kind,
        EventKind::MessageTaken {
            command_id: crate::id::CommandId(41)
        }
    );
    // Text blocks, two inputs: each taken once.
    let blocks = r#"{"isSidechain":false,"attachment":{"type":"queued_command","commandMode":"prompt","prompt":[{"type":"text","text":"a\n\n[spawn message #5]"},{"type":"text","text":"b\n\n[spawn message #6]"}]},"type":"attachment","uuid":"q2"}"#;
    assert_eq!(
        kinds(blocks),
        vec![
            ("message.taken".into(), Some("q2:taken:5".into())),
            ("message.taken".into(), Some("q2:taken:6".into())),
        ]
    );
    // Without a marker (a person's own typing): nothing.
    let plain = r#"{"isSidechain":false,"attachment":{"type":"queued_command","commandMode":"prompt","prompt":"stop after this"},"type":"attachment","uuid":"q3"}"#;
    assert!(kinds(plain).is_empty());
    // A job's notification quoting a marker: it ends its job, takes
    // nothing.
    let notice = r#"{"isSidechain":false,"attachment":{"type":"queued_command","commandMode":"task-notification","prompt":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"echo [spawn message #41]\" completed (exit code 0)</summary>\n</task-notification>"},"type":"attachment","uuid":"q4"}"#;
    let names: Vec<String> = kinds(notice).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["job.ended"], "{:?}", kinds(notice));
    // A sub-agent's input stays ignored.
    let sidechain = r#"{"isSidechain":true,"attachment":{"type":"queued_command","commandMode":"prompt","prompt":"x\n\n[spawn message #41]"},"type":"attachment","uuid":"q5"}"#;
    assert!(kinds(sidechain).is_empty());
}

#[test]
fn a_transcript_gives_the_turn_and_its_tools() {
    let prompt = format!(
        r#"{{"type":"user","uuid":"u1",{AT},"message":{{"role":"user","content":"fix it"}}}}"#
    );
    assert_eq!(
        kinds(&prompt),
        vec![("message.received".into(), Some("u1".into()))]
    );
    let tool = format!(
        r#"{{"type":"assistant","uuid":"a1",{AT},"message":{{"content":[{{"type":"tool_use","id":"toolu_1","name":"Bash","input":{{}}}}],"stop_reason":"tool_use"}}}}"#
    );
    assert_eq!(
        kinds(&tool),
        vec![("tool.started".into(), Some("toolu_1:started".into()))]
    );
    let done = format!(
        r#"{{"type":"user","uuid":"u2",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}}]}}}}"#
    );
    assert_eq!(
        kinds(&done),
        vec![("tool.completed".into(), Some("toolu_1:completed".into()))]
    );
    let failed = format!(
        r#"{{"type":"user","uuid":"u3",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_2","is_error":true,"content":[{{"type":"text","text":"exit 1"}}]}}]}}}}"#
    );
    let event = claude_line(&failed).remove(0);
    assert_eq!(
        event.kind,
        EventKind::ToolFailed {
            tool_use_id: "toolu_2".into(),
            error: "exit 1".into()
        }
    );
    let end =
        format!(r#"{{"type":"system","subtype":"turn_duration","uuid":"s1",{AT},"durationMs":5}}"#);
    assert_eq!(
        kinds(&end),
        vec![("turn.stopped".into(), Some("s1".into()))]
    );
    let error = format!(
        r#"{{"type":"assistant","uuid":"a2",{AT},"isApiErrorMessage":true,"message":{{"content":[{{"type":"text","text":"API Error: 529 overloaded"}}]}}}}"#
    );
    assert_eq!(
        claude_line(&error)[0].kind,
        EventKind::TurnFailed {
            error: "API Error: 529 overloaded".into(),
            status: None,
            error_kind: None,
        }
    );
    // Claude Code 2.1's line: the engine's own tags are kept, so a
    // recovery can tell a model outage from an expired login.
    let tagged = format!(
        r#"{{"type":"assistant","uuid":"a3",{AT},"isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,"message":{{"content":[{{"type":"text","text":"API Error: 429 quota"}}]}}}}"#
    );
    assert_eq!(
        claude_line(&tagged)[0].kind,
        EventKind::TurnFailed {
            error: "API Error: 429 quota".into(),
            status: Some(429),
            error_kind: Some("rate_limit".into()),
        }
    );
}

#[test]
fn old_side_meta_and_unknown_lines_give_nothing() {
    let side = format!(
        r#"{{"type":"user","uuid":"u1",{AT},"isSidechain":true,"message":{{"content":"x"}}}}"#
    );
    assert!(kinds(&side).is_empty());
    let meta =
        format!(r#"{{"type":"user","uuid":"u1",{AT},"isMeta":true,"message":{{"content":"x"}}}}"#);
    assert!(kinds(&meta).is_empty());
    let command = format!(
        r#"{{"type":"user","uuid":"u1",{AT},"message":{{"content":"<command-name>/clear</command-name>"}}}}"#
    );
    assert!(kinds(&command).is_empty());
    assert!(kinds(r#"{"type":"mode","mode":"normal","sessionId":"x"}"#).is_empty());
    assert!(kinds("not json").is_empty());
    let interrupted = format!(
        r#"{{"type":"user","uuid":"u9",{AT},"message":{{"content":[{{"type":"text","text":"[Request interrupted by user]"}}]}}}}"#
    );
    assert_eq!(
        kinds(&interrupted),
        vec![("turn.stopped".into(), Some("u9".into()))]
    );
}

/// Claude Code writes a `compact_boundary` system line when it compacts
/// the session's context: it is `session.compacted`, keyed by the line, so
/// reading the transcript again records it once; the trigger and the tokens
/// before it come from its `compactMetadata` when it has one. A
/// sub-agent's compaction is the sub-agent's.
#[test]
fn a_compact_boundary_line_is_session_compacted_once() {
    let line = format!(
        r#"{{"type":"system","subtype":"compact_boundary","uuid":"c1",{AT},"content":"Conversation compacted","compactMetadata":{{"trigger":"auto","preTokens":155000}}}}"#
    );
    assert_eq!(
        kinds(&line),
        vec![("session.compacted".into(), Some("c1:compacted".into()))]
    );
    assert_eq!(
        claude_line(&line)[0].kind,
        EventKind::SessionCompacted {
            trigger: Some("auto".into()),
            pre_tokens: Some(155_000),
        }
    );
    let bare = format!(r#"{{"type":"system","subtype":"compact_boundary","uuid":"c2",{AT}}}"#);
    assert_eq!(
        claude_line(&bare)[0].kind,
        EventKind::SessionCompacted {
            trigger: None,
            pre_tokens: None,
        }
    );
    let sidechain = format!(
        r#"{{"type":"system","subtype":"compact_boundary","uuid":"c3","isSidechain":true,{AT}}}"#
    );
    assert!(claude_line(&sidechain).is_empty());
}

#[test]
fn claude_tool_results_capture_redacted_and_bounded_output_preview() {
    // 1) Plain string content with secret is redacted.
    let ok_str = format!(
        r#"{{"type":"user","uuid":"u10",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"fn main() {{}}\nPGPASSWORD=secret_pw_xyz"}}]}}}}"#
    );
    let events = claude_line(&ok_str);
    assert_eq!(events.len(), 1);
    match &events[0].kind {
        EventKind::ToolCompleted {
            tool_use_id,
            output_preview: Some(preview),
            ..
        } => {
            assert_eq!(tool_use_id, "toolu_1");
            assert!(preview.contains("fn main()"), "{preview}");
            assert!(!preview.contains("secret_pw_xyz"), "{preview}");
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }

    // 2) Text block array with long text crossing MAX_OUTPUT_PREVIEW_CHARS is truncated cleanly,
    // and whitespace-only / empty content yields None.
    let filler = "a".repeat(1995);
    let secret_tail = "sk-0123456789abcdefghijklmnop";
    let combined = format!("{filler}{secret_tail}");
    let ok_blocks = format!(
        r#"{{"type":"user","uuid":"u11",{AT},"message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_2","content":[{{"type":"text","text":{}}}]}},{{"type":"tool_result","tool_use_id":"toolu_3","content":"   "}}]}}}} "#,
        serde_json::to_string(&combined).expect("json")
    );
    let events = claude_line(&ok_blocks);
    assert_eq!(events.len(), 2);
    match &events[0].kind {
        EventKind::ToolCompleted {
            tool_use_id,
            output_preview: Some(preview),
            ..
        } => {
            assert_eq!(tool_use_id, "toolu_2");
            assert_eq!(
                preview.chars().count(),
                crate::ingest::MAX_OUTPUT_PREVIEW_CHARS
            );
            assert!(preview.ends_with('…'));
            assert!(!preview.contains("sk-0123456789"), "{preview}");
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }
    assert_eq!(
        events[1].kind,
        EventKind::ToolCompleted {
            tool_use_id: "toolu_3".to_string(),
            duration_ms: None,
            output_preview: None,
        }
    );
}
