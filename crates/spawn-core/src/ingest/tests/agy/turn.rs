#![cfg(test)]
//! A turn that stays open while its background work runs, failures and
//! gaps, and a second read.

use super::{CONV, SUB, content, cursor, key, kinds, line, system};
use crate::event::{BackgroundJobKind, EventKind, JobEnd};
use crate::id::CommandId;
use crate::ingest::agy_line;

/// The probe's turn (agy 1.5.14): two background commands and a
/// subagent; agy answers in prose while they run (no turn end), the
/// subagent reports, a reminder with no sender comes, the jobs report,
/// and only the last answer ends the turn.
#[allow(clippy::too_many_lines)] // one probed turn, line by line, in transcript order
#[test]
fn a_turn_stays_open_while_its_jobs_and_subagent_run() {
    let mut cursor = cursor();
    let prompt = crate::message::marked("do it", CommandId(42), true);
    let user = format!(
        r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T14:25:59Z","content":{}}}"#,
        serde_json::to_string(&format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>")).expect("json")
    );
    let events = agy_line(&user, &mut cursor);
    assert_eq!(kinds(&events), ["received", "taken"]);
    assert_eq!(key(&events[0]), format!("{CONV}:0:received"));
    assert_eq!(
        events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(42)
        }
    );
    assert_eq!(key(&events[1]), format!("{CONV}:0:taken:42"));

    let calls = line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        r#","model":"gemini-3.8-flash-low","input_tokens":8874,"cache_read_tokens":0,"output_tokens":134,"tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 25; echo JOB_A_DONE"}},{"name":"run_command","args":{"CommandLine":"sleep 40"}},{"name":"invoke_subagent","args":{"Prompt":"count"}}]"#,
    );
    let events = agy_line(&calls, &mut cursor);
    assert_eq!(
        kinds(&events),
        ["usage", "tool.started", "tool.started", "tool.started"]
    );
    let EventKind::ModelUsage {
        message_id,
        model,
        input_tokens,
        output_tokens,
        ..
    } = &events[0].kind
    else {
        panic!("usage first");
    };
    assert_eq!(message_id, &format!("{CONV}:1"));
    assert_eq!(model, "gemini-3.8-flash-low");
    assert_eq!((*input_tokens, *output_tokens), (8874, 134));
    let EventKind::ToolStarted {
        tool_name,
        tool_use_id,
        summary,
        ..
    } = &events[1].kind
    else {
        panic!("a tool");
    };
    assert_eq!(tool_name, "run_command");
    assert_eq!(tool_use_id, &format!("{CONV}:1:0"));
    assert!(
        summary
            .as_deref()
            .is_some_and(|summary| summary.starts_with("sleep")),
        "{summary:?}"
    );

    for task in [2, 3] {
        let running = line(
            task,
            "GENERIC",
            "RUNNING",
            &content(&format!(
                "Created At: x\nTool is running as a background task with task id: \
                     {CONV}/task-{task}\nTask Description: sleep"
            )),
        );
        let events = agy_line(&running, &mut cursor);
        assert_eq!(kinds(&events), ["tool.completed", "job.started"]);
        assert_eq!(
            events[1].kind,
            EventKind::JobStarted {
                job_id: format!("{CONV}/task-{task}"),
                kind: BackgroundJobKind::Bash
            }
        );
    }
    // The subagent's step is written DONE at once.
    let created = line(
        4,
        "GENERIC",
        "DONE",
        &content(&format!(
            "Created At: x\nCreated the following subagent:\n{{\n  \"conversationId\": \
                 \"{SUB}\",\n  \"logAbsoluteUri\": \"file:///x\"\n}}\nThe subagent will send"
        )),
    );
    let events = agy_line(&created, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "job.started"]);
    assert_eq!(
        events[1].kind,
        EventKind::JobStarted {
            job_id: SUB.to_string(),
            kind: BackgroundJobKind::Agent
        }
    );
    assert!(cursor.pending_tools.is_empty());

    // Prose while the work runs: no turn end.
    let waiting = line(
        5,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","model":"m","input_tokens":1,"output_tokens":2,"cache_read_tokens":3{}"#,
            content("Waiting.")
        ),
    );
    assert_eq!(kinds(&agy_line(&waiting, &mut cursor)), ["usage"]);

    let reported = system(
        6,
        &format!(
            "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender={SUB} priority=HIGH \
                 content=1\n</SYSTEM_MESSAGE>"
        ),
    );
    let events = agy_line(&reported, &mut cursor);
    assert_eq!(
        events[0].kind,
        EventKind::JobEnded {
            job_id: SUB.to_string(),
            how: JobEnd::Completed
        }
    );
    assert_eq!(key(&events[0]), format!("{CONV}:6:job:{SUB}:ended"));
    // A reminder with no sender ends nothing.
    let reminder = system(
        7,
        "<SYSTEM_MESSAGE>\nReminder: work efficiently.\n</SYSTEM_MESSAGE>",
    );
    assert!(agy_line(&reminder, &mut cursor).is_empty());
    let still = line(8, "PLANNER_RESPONSE", "DONE", &content("Job A next."));
    assert!(agy_line(&still, &mut cursor).is_empty());

    let job = |step: u64, task: u64, code: i32| {
        system(
            step,
            &format!(
                "[Message] timestamp=x sender={CONV}/task-{task} priority=HIGH \
                     content=Task id \"{CONV}/task-{task}\" finished with result:\nCommand \
                     exited with code {code}.\n"
            ),
        )
    };
    let events = agy_line(&job(10, 2, 0), &mut cursor);
    assert_eq!(
        events[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Completed
        }
    );
    // Step 11 is a gap: nothing waits for it.
    let events = agy_line(&job(12, 3, 1), &mut cursor);
    assert_eq!(
        events[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-3"),
            how: JobEnd::Failed
        }
    );
    assert!(!cursor.work_open());
    let done = line(13, "PLANNER_RESPONSE", "DONE", &content("ALL_DONE 1"));
    let events = agy_line(&done, &mut cursor);
    assert_eq!(kinds(&events), ["turn.stopped"]);
    assert_eq!(key(&events[0]), format!("{CONV}:13:stopped"));
    // A second report of a job already ended adds nothing.
    assert!(agy_line(&job(14, 2, 0), &mut cursor).is_empty());
}

/// A failed tool (`ERROR` with `error`), a command that exited non-zero
/// (`DONE`), a truncated line and an unknown status: all read, none
/// refused; an interrupt's gap ends its call at the next prompt.
#[test]
fn failures_truncations_and_gaps_are_read() {
    let mut cursor = cursor();
    let call = |step: u64| {
        line(
            step,
            "PLANNER_RESPONSE",
            "DONE",
            r#","tool_calls":[{"name":"read_file","args":{}}]"#,
        )
    };
    assert_eq!(kinds(&agy_line(&call(1), &mut cursor)), ["tool.started"]);
    let failed = line(
        2,
        "GENERIC",
        "ERROR",
        &format!(
            r#","error":"file does not exist"{}"#,
            content("Encountered error in step execution: file does not exist")
        ),
    );
    assert_eq!(kinds(&agy_line(&failed, &mut cursor)), ["tool.completed"]);
    assert_eq!(kinds(&agy_line(&call(3), &mut cursor)), ["tool.started"]);
    let exited = line(
        4,
        "GENERIC",
        "DONE",
        &format!(
            r#","truncated_fields":["content"]{}"#,
            content("Command exited with code 1.")
        ),
    );
    assert_eq!(kinds(&agy_line(&exited, &mut cursor)), ["tool.completed"]);
    let odd = line(5, "GENERIC", "SOMETHING_NEW", "");
    assert!(agy_line(&odd, &mut cursor).is_empty());
    assert_eq!(kinds(&agy_line(&call(6), &mut cursor)), ["tool.started"]);
    let user = r#"{"step_index":9,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T14:30:00Z","content":"again"}"#;
    let events = agy_line(user, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "received"]);
    assert_eq!(key(&events[0]), format!("{CONV}:6:0:completed"));
    assert_eq!(cursor.last_step, Some(9));
    for junk in ["", "not json", "{}", r#"{"type":"USER_INPUT"}"#] {
        assert!(agy_line(junk, &mut cursor).is_empty(), "{junk}");
    }
}

/// The same lines read again through a fresh cursor give the same keys.
#[test]
fn reading_again_gives_the_same_keys() {
    let lines = [
        r#"{"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hi"}"#.to_string(),
        line(
            1,
            "PLANNER_RESPONSE",
            "DONE",
            r#","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls"}}]"#,
        ),
        line(2, "GENERIC", "DONE", &content("ok")),
        line(3, "PLANNER_RESPONSE", "DONE", &content("done")),
    ];
    let keys = || {
        let mut cursor = cursor();
        lines
            .iter()
            .flat_map(|line| agy_line(line, &mut cursor))
            .map(|event| event.source_event_id.expect("keyed"))
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(), keys());
    assert_eq!(keys().len(), 4);
}

#[test]
fn agy_file_search_mcp_summaries_and_redacted_output_preview() {
    let mut cursor = cursor();
    let calls = line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        r#","tool_calls":[
            {"name":"read_file","args":{"Path":"crates/spawn-cli/src/serve/hardware.rs","StartLine":1,"EndLine":80}},
            {"name":"edit_file","args":{"Path":"crates/spawn-cli/src/serve/hardware.rs","Target":"a","Replacement":"b"}},
            {"name":"write_file","args":{"Path":".spawn/notes.md","Content":"hi"}},
            {"name":"grep_search","args":{"Query":"node_v1","SearchPath":"crates/spawn-postgres"}},
            {"name":"list_dir","args":{"DirectoryPath":"crates/spawn-core/src/ingest"}},
            {"name":"mcp_custom_tool","args":{"toolSummary":"Fetch PR review status"}}
        ]"#,
    );
    let started_events = agy_line(&calls, &mut cursor);
    assert_eq!(
        kinds(&started_events),
        [
            "tool.started",
            "tool.started",
            "tool.started",
            "tool.started",
            "tool.started",
            "tool.started",
        ]
    );
    let summaries: Vec<(&str, Option<&str>, bool)> = started_events
        .iter()
        .map(|ev| match &ev.kind {
            EventKind::ToolStarted {
                tool_name,
                summary,
                summary_whole,
                ..
            } => (tool_name.as_str(), summary.as_deref(), *summary_whole),
            other => panic!("expected ToolStarted, got {other:?}"),
        })
        .collect();
    assert_eq!(
        summaries,
        vec![
            (
                "read_file",
                Some("crates/spawn-cli/src/serve/hardware.rs:1-80"),
                true
            ),
            (
                "edit_file",
                Some("crates/spawn-cli/src/serve/hardware.rs"),
                false
            ),
            ("write_file", Some(".spawn/notes.md"), false),
            (
                "grep_search",
                Some("\"node_v1\" in crates/spawn-postgres"),
                false
            ),
            (
                "list_dir",
                Some("crates/spawn-core/src/ingest"),
                true
            ),
            ("mcp_custom_tool", Some("Fetch PR review status"), false),
        ]
    );

    // Output preview carries redacted & bounded file content while preserving tool.completed.
    let long_prefix = "line ".repeat(420); // 2100 chars -> exceeds MAX_OUTPUT_PREVIEW_CHARS
    let secret_crossing = format!("{long_prefix}\nAuthorization: Bearer agy_secret_token_987654321");
    let res1 = line(2, "GENERIC", "DONE", &content(&secret_crossing));
    let ev1 = agy_line(&res1, &mut cursor);
    assert_eq!(kinds(&ev1), ["tool.completed"]);
    match &ev1[0].kind {
        EventKind::ToolCompleted { output_preview, .. } => {
            let preview = output_preview.as_deref().expect("output_preview");
            assert!(
                preview.chars().count() <= crate::ingest::MAX_OUTPUT_PREVIEW_CHARS,
                "len={}",
                preview.chars().count()
            );
            assert!(preview.ends_with('…'), "{preview}");
            assert!(!preview.contains("agy_secret_token_987654321"));
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }

    // Secret in body within window is also redacted cleanly.
    let res2 = line(
        3,
        "GENERIC",
        "DONE",
        &content("TOKEN=sk-0123456789abcdefghij\nok"),
    );
    let ev2 = agy_line(&res2, &mut cursor);
    match &ev2[0].kind {
        EventKind::ToolCompleted {
            output_preview: Some(preview),
            ..
        } => {
            assert!(!preview.contains("sk-0123456789abcdefghij"), "{preview}");
            assert!(preview.contains("ok"), "{preview}");
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }
}
