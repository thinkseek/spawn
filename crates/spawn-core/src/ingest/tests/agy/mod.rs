#![cfg(test)]
//! agy's full transcript, read line by line through a cursor.

use crate::driver::LineCursor;
use crate::event::EventKind;
use crate::ingest::{Normalized, agy_line};

mod cancel;
mod generic;
mod system_message;
mod turn;

const CONV: &str = "11111111-2222-4333-8444-555555555555";
const SUB: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";

fn cursor() -> LineCursor {
    LineCursor {
        native: CONV.to_string(),
        ..LineCursor::default()
    }
}

fn line(step: u64, kind: &str, status: &str, rest: &str) -> String {
    format!(
        r#"{{"step_index":{step},"source":"MODEL","type":"{kind}","status":"{status}","created_at":"2026-11-25T14:26:03Z"{rest}}}"#
    )
}

fn content(text: &str) -> String {
    format!(
        r#","content":{}"#,
        serde_json::to_string(text).expect("json")
    )
}

fn system(step: u64, text: &str) -> String {
    format!(
        r#"{{"step_index":{step},"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-25T14:26:20Z","content":{}}}"#,
        serde_json::to_string(text).expect("json")
    )
}

fn kinds(events: &[Normalized]) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| match event.kind {
            EventKind::MessageReceived {} => "received",
            EventKind::MessageTaken { .. } => "taken",
            EventKind::ModelUsage { .. } => "usage",
            EventKind::ToolStarted { .. } => "tool.started",
            EventKind::ToolCompleted { .. } => "tool.completed",
            EventKind::JobStarted { .. } => "job.started",
            EventKind::JobEnded { .. } => "job.ended",
            EventKind::TurnStopped { .. } => "turn.stopped",
            _ => "other",
        })
        .collect()
}

fn key(event: &Normalized) -> &str {
    event.source_event_id.as_deref().expect("keyed")
}

fn start_task(cursor: &mut LineCursor, step_call: u64, step_running: u64, cmd: &str) {
    let start = line(
        step_call,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(r#","tool_calls":[{{"name":"run_command","args":{{"CommandLine":"{cmd}"}}}}]"#),
    );
    agy_line(&start, cursor);
    let running = line(
        step_running,
        "GENERIC",
        "RUNNING",
        &content(&format!(
            "Tool is running as a background task with task id: {CONV}/task-{step_running}"
        )),
    );
    agy_line(&running, cursor);
}
