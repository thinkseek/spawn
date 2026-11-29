#![cfg(test)]
//! `GENERIC` steps' terminal statuses and status polls on open work.

use super::{CONV, content, cursor, kinds, line, start_task};
use crate::event::{EventKind, JobEnd};
use crate::ingest::agy_line;

#[test]
fn generic_terminal_statuses_and_status_polls_handle_open_work_accurately() {
    let mut cursor = cursor();
    start_task(&mut cursor, 1, 2, "sleep 60");

    // Malformed PLANNER_RESPONSE ERROR with tool_calls must not push into pending_tools.
    let bad_planner = line(
        3,
        "PLANNER_RESPONSE",
        "ERROR",
        r#","error":"malformed function call","tool_calls":[{"name":"manage_task","args":{"Action":"kill","TaskId":"x"}}]"#,
    );
    assert!(agy_line(&bad_planner, &mut cursor).is_empty());
    assert!(cursor.pending_tools.is_empty());
    assert!(cursor.pending_cancels.is_empty());

    // Polling manage_task(status) with Status: RUNNING and list() keeps job open.
    agy_line(
        &line(
            4,
            "PLANNER_RESPONSE",
            "DONE",
            &format!(
                r#","tool_calls":[{{"name":"manage_task","args":{{"Action":"status","TaskId":"{CONV}/task-2"}}}},{{"name":"manage_task","args":{{"Action":"list"}}}}]"#
            ),
        ),
        &mut cursor,
    );
    let status_running = line(
        5,
        "GENERIC",
        "DONE",
        &content(&format!("Task: {CONV}/task-2\nStatus: RUNNING")),
    );
    assert_eq!(
        kinds(&agy_line(&status_running, &mut cursor)),
        ["tool.completed"]
    );
    let list_running = line(
        6,
        "GENERIC",
        "DONE",
        &content(&format!(
            "You have 1 background task(s) currently running:\n[{{\"taskId\":\"{CONV}/task-2\"}}]"
        )),
    );
    assert_eq!(
        kinds(&agy_line(&list_running, &mut cursor)),
        ["tool.completed"]
    );
    assert!(cursor.work_open());

    // GENERIC with CANCELLED status naming tracked task closes it.
    agy_line(
        &line(
            7,
            "PLANNER_RESPONSE",
            "DONE",
            r#","tool_calls":[{"name":"read_file","args":{}}]"#,
        ),
        &mut cursor,
    );
    let cancelled = line(
        8,
        "GENERIC",
        "CANCELLED",
        &content(&format!("Task {CONV}/task-2 cancelled by host")),
    );
    let events = agy_line(&cancelled, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "job.ended"]);
    assert_eq!(
        events[1].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Stopped,
        }
    );
    assert!(!cursor.work_open());

    // Second task closed via manage_task(status) returning Status: DONE.
    start_task(&mut cursor, 9, 10, "echo ok");
    agy_line(
        &line(
            11,
            "PLANNER_RESPONSE",
            "DONE",
            &format!(
                r#","tool_calls":[{{"name":"manage_task","args":{{"Action":"status","TaskId":"{CONV}/task-10"}}}}]"#
            ),
        ),
        &mut cursor,
    );
    let status_done = line(
        12,
        "GENERIC",
        "DONE",
        &content(&format!(
            "Task: {CONV}/task-10\nStatus: DONE\nCommand exited with code 0."
        )),
    );
    let events = agy_line(&status_done, &mut cursor);
    assert_eq!(
        events[1].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-10"),
            how: JobEnd::Completed,
        }
    );
    assert!(!cursor.work_open());
}
