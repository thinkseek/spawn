#![cfg(test)]
//! `manage_task` and `manage_subagents` kills: closed only on success.

use super::{CONV, content, cursor, key, kinds, line, system};
use crate::event::{EventKind, JobEnd};
use crate::ingest::agy_line;

#[test]
fn manage_task_kill_succeeded_closes_job_and_allows_turn_stopped() {
    let mut cursor = cursor();
    let start_call = line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        r#","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 60"}}]"#,
    );
    assert_eq!(kinds(&agy_line(&start_call, &mut cursor)), ["tool.started"]);

    let running = line(
        2,
        "GENERIC",
        "RUNNING",
        &content(&format!(
            "Created At: x\nTool is running as a background task with task id: {CONV}/task-2"
        )),
    );
    assert_eq!(
        kinds(&agy_line(&running, &mut cursor)),
        ["tool.completed", "job.started"]
    );
    assert!(cursor.work_open());

    // While open, prose PLANNER_RESPONSE emits no TurnStopped.
    let wait_prose = line(3, "PLANNER_RESPONSE", "DONE", &content("Still running."));
    assert!(agy_line(&wait_prose, &mut cursor).is_empty());

    // manage_task(kill) -> GENERIC DONE closes the job with JobEnd::Killed.
    let kill_call = line(
        4,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","tool_calls":[{{"name":"manage_task","args":{{"Action":"kill","TaskId":"{CONV}/task-2"}}}}]"#
        ),
    );
    assert_eq!(kinds(&agy_line(&kill_call, &mut cursor)), ["tool.started"]);

    let kill_done = line(
        5,
        "GENERIC",
        "DONE",
        &content(&format!("Task \"{CONV}/task-2\" cancelled.")),
    );
    let events = agy_line(&kill_done, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "job.ended"]);
    assert_eq!(
        events[1].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Killed,
        }
    );
    assert!(!cursor.work_open());
    assert!(cursor.pending_cancels.is_empty());

    // Subsequent prose emits TurnStopped cleanly.
    let done = line(6, "PLANNER_RESPONSE", "DONE", &content("Cancelled."));
    let events = agy_line(&done, &mut cursor);
    assert_eq!(kinds(&events), ["turn.stopped"]);
    assert_eq!(key(&events[0]), format!("{CONV}:6:stopped"));

    // Late SYSTEM_MESSAGE for already-closed task does not duplicate JobEnded.
    let late = system(
        7,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH content=Task id \"{CONV}/task-2\" was canceled with result:\nTool execution was canceled"
        ),
    );
    assert!(agy_line(&late, &mut cursor).is_empty());
}

#[test]
fn manage_task_kill_failed_does_not_close_open_job() {
    let mut cursor = cursor();
    let start = line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        r#","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 60"}}]"#,
    );
    agy_line(&start, &mut cursor);
    let running = line(
        2,
        "GENERIC",
        "RUNNING",
        &content(&format!(
            "Tool is running as a background task with task id: {CONV}/task-2"
        )),
    );
    agy_line(&running, &mut cursor);

    // Failed kill via status=ERROR (must not match error text containing task id).
    let kill1 = line(
        3,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","tool_calls":[{{"name":"manage_task","args":{{"Action":"kill","TaskId":"{CONV}/task-2"}}}}]"#
        ),
    );
    agy_line(&kill1, &mut cursor);
    let kill1_err = line(
        4,
        "GENERIC",
        "ERROR",
        &format!(
            r#","error":"cannot kill task \"{CONV}/task-2\": permission denied"{}"#,
            content(&format!(
                "Encountered error in step execution: cannot kill task \"{CONV}/task-2\": permission denied"
            ))
        ),
    );
    let events = agy_line(&kill1_err, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed"]);
    assert!(cursor.work_open());

    // Failed kill via status=DONE whose body reports an error.
    let kill2 = line(
        5,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","tool_calls":[{{"name":"manage_task","args":{{"Action":"kill","TaskId":"{CONV}/task-2"}}}}]"#
        ),
    );
    agy_line(&kill2, &mut cursor);
    let kill2_err_body = line(
        6,
        "GENERIC",
        "DONE",
        &content(&format!(
            "Encountered error in step execution: cannot kill task \"{CONV}/task-2\": task busy"
        )),
    );
    let events = agy_line(&kill2_err_body, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed"]);
    assert!(cursor.work_open());

    // Prose still emits no TurnStopped while job remains open.
    assert!(
        agy_line(
            &line(7, "PLANNER_RESPONSE", "DONE", &content("waiting")),
            &mut cursor
        )
        .is_empty()
    );

    // Actual completion closes it and allows TurnStopped.
    let finished = system(
        8,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH content=Task id \"{CONV}/task-2\" finished with result:\nCommand exited with code 0."
        ),
    );
    let events = agy_line(&finished, &mut cursor);
    assert_eq!(
        events[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Completed,
        }
    );
    assert!(!cursor.work_open());
    let done = agy_line(
        &line(9, "PLANNER_RESPONSE", "DONE", &content("done")),
        &mut cursor,
    );
    assert_eq!(kinds(&done), ["turn.stopped"]);
}

#[test]
fn manage_subagents_kill_and_kill_all_close_exact_subagents() {
    let sub1 = "66666666-7777-4888-8999-aaaaaaaaaaa1";
    let sub2 = "66666666-7777-4888-8999-aaaaaaaaaaa2";
    let sub3 = "66666666-7777-4888-8999-aaaaaaaaaaa3";
    let mut cursor = cursor();

    let launch = line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        r#","tool_calls":[{"name":"invoke_subagent","args":{"Prompt":"a"}},{"name":"invoke_subagent","args":{"Prompt":"b"}},{"name":"invoke_subagent","args":{"Prompt":"c"}}]"#,
    );
    agy_line(&launch, &mut cursor);
    for (step, sub) in [(2, sub1), (3, sub2), (4, sub3)] {
        let created = line(
            step,
            "GENERIC",
            "DONE",
            &content(&format!(
                "Created the following subagent:\n{{\n  \"conversationId\": \"{sub}\"\n}}"
            )),
        );
        agy_line(&created, &mut cursor);
    }
    assert_eq!(cursor.open_subagents.len(), 3);

    // Kill only sub1.
    let kill_one = line(
        5,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","tool_calls":[{{"name":"manage_subagents","args":{{"Action":"kill","ConversationIds":["{sub1}"]}}}}]"#
        ),
    );
    agy_line(&kill_one, &mut cursor);
    let kill_one_done = line(6, "GENERIC", "DONE", &content("Killed 1 subagent(s)."));
    let events = agy_line(&kill_one_done, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "job.ended"]);
    assert_eq!(
        events[1].kind,
        EventKind::JobEnded {
            job_id: sub1.to_string(),
            how: JobEnd::Killed,
        }
    );
    assert_eq!(cursor.open_subagents.len(), 2);

    // Failed kill on sub2 closes nothing.
    let kill_fail = line(
        7,
        "PLANNER_RESPONSE",
        "DONE",
        &format!(
            r#","tool_calls":[{{"name":"manage_subagents","args":{{"Action":"kill","ConversationIds":["{sub2}"]}}}}]"#
        ),
    );
    agy_line(&kill_fail, &mut cursor);
    let kill_fail_err = line(
        8,
        "GENERIC",
        "ERROR",
        &format!(r#","error":"failed"{}"#, content("cannot kill subagent")),
    );
    let events = agy_line(&kill_fail_err, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed"]);
    assert_eq!(cursor.open_subagents.len(), 2);

    // kill_all closes remaining sub2 and sub3.
    let kill_all = line(
        9,
        "PLANNER_RESPONSE",
        "DONE",
        r#","tool_calls":[{"name":"manage_subagents","args":{"Action":"kill_all"}}]"#,
    );
    agy_line(&kill_all, &mut cursor);
    let kill_all_done = line(10, "GENERIC", "DONE", &content("All subagents killed."));
    let events = agy_line(&kill_all_done, &mut cursor);
    assert_eq!(kinds(&events), ["tool.completed", "job.ended", "job.ended"]);
    assert!(!cursor.work_open());

    let stop = agy_line(
        &line(11, "PLANNER_RESPONSE", "DONE", &content("All stopped.")),
        &mut cursor,
    );
    assert_eq!(kinds(&stop), ["turn.stopped"]);
}
