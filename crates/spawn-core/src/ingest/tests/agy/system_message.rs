#![cfg(test)]
//! `SYSTEM_MESSAGE` notices: a sender reporting back, still-running and
//! global stop notices, explicit kills.

use super::{CONV, SUB, content, cursor, kinds, line, start_task, system};
use crate::event::{EventKind, JobEnd};
use crate::ingest::agy_line;

#[test]
fn system_message_task_cancellation_still_running_and_exit_code() {
    let mut cursor = cursor();
    start_task(&mut cursor, 1, 2, "a");
    start_task(&mut cursor, 3, 4, "b");
    start_task(&mut cursor, 5, 6, "c");

    // "Background command is still running after 300s:" must NOT close task-2.
    let still_running = system(
        7,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH \
                 content=Background command is still running after 300s: sleep 600"
        ),
    );
    assert!(agy_line(&still_running, &mut cursor).is_empty());
    assert!(cursor.open_jobs.contains(&format!("{CONV}/task-2")));

    let canceled = system(
        8,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH \
                 content=Task id \"{CONV}/task-2\" was canceled with result:\n\
                 Tool execution was canceled"
        ),
    );
    assert_eq!(
        agy_line(&canceled, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Stopped,
        }
    );

    let passed_with_word = system(
        9,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-4 priority=HIGH \
                 content=Task id \"{CONV}/task-4\" finished with result:\n\
                 Command exited with code 0.\ntest test_cancelled ... ok"
        ),
    );
    assert_eq!(
        agy_line(&passed_with_word, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-4"),
            how: JobEnd::Completed,
        }
    );

    let timed_out = system(
        10,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-6 priority=HIGH \
                 content=Task id \"{CONV}/task-6\" timed out after 300s"
        ),
    );
    assert_eq!(
        agy_line(&timed_out, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-6"),
            how: JobEnd::Expired,
        }
    );
    assert!(!cursor.work_open());
}

#[test]
fn system_message_subagent_and_global_force_cancel_notices() {
    let mut cursor = cursor();
    start_task(&mut cursor, 1, 2, "a");
    start_task(&mut cursor, 3, 4, "b");
    agy_line(
        &line(
            5,
            "PLANNER_RESPONSE",
            "DONE",
            r#","tool_calls":[{"name":"invoke_subagent","args":{"Prompt":"s"}}]"#,
        ),
        &mut cursor,
    );
    agy_line(
        &line(
            6,
            "GENERIC",
            "DONE",
            &content(&format!(
                "Created the following subagent:\n{{\n  \"conversationId\": \"{SUB}\"\n}}"
            )),
        ),
        &mut cursor,
    );

    // Subagent prose mentioning "failed test" stays Completed.
    let sub_done = system(
        7,
        &format!(
            "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender={SUB} priority=HIGH \
                 content=Done, I fixed the failed test.\n</SYSTEM_MESSAGE>"
        ),
    );
    assert_eq!(
        agy_line(&sub_done, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: SUB.to_string(),
            how: JobEnd::Completed,
        }
    );

    // Global force cancellation notice drains remaining task-2 and task-4 as Killed.
    let force_cancel = system(
        8,
        "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=system priority=LOW \
             content=[Notice] All your subagents and background tasks have been stopped due to user force cancellation.\n\
             </SYSTEM_MESSAGE>",
    );
    let ended: Vec<_> = agy_line(&force_cancel, &mut cursor)
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        ended,
        vec![
            EventKind::JobEnded {
                job_id: format!("{CONV}/task-2"),
                how: JobEnd::Killed,
            },
            EventKind::JobEnded {
                job_id: format!("{CONV}/task-4"),
                how: JobEnd::Killed,
            },
        ]
    );
    assert!(!cursor.work_open());
    let turn_done = agy_line(
        &line(9, "PLANNER_RESPONSE", "DONE", &content("done")),
        &mut cursor,
    );
    assert_eq!(kinds(&turn_done), ["turn.stopped"]);
}

#[test]
fn subagent_explicit_kill_and_server_restart_notice_close_work() {
    let mut cursor = cursor();
    start_task(&mut cursor, 1, 2, "watch");
    agy_line(
        &line(
            3,
            "PLANNER_RESPONSE",
            "DONE",
            r#","tool_calls":[{"name":"invoke_subagent","args":{"Prompt":"work"}}]"#,
        ),
        &mut cursor,
    );
    agy_line(
        &line(
            4,
            "GENERIC",
            "DONE",
            &content(&format!(
                "Created the following subagent:\n{{\n  \"conversationId\": \"{SUB}\"\n}}"
            )),
        ),
        &mut cursor,
    );

    // Explicit subagent kill notice -> Killed.
    let sub_killed = system(
        5,
        &format!(
            "[Message] timestamp=x sender={SUB} priority=HIGH content=Subagent \"{SUB}\" was killed"
        ),
    );
    assert_eq!(
        agy_line(&sub_killed, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: SUB.to_string(),
            how: JobEnd::Killed,
        }
    );

    // Server restart notice drains open task -> Stopped.
    let restart = system(
        6,
        "[Message] timestamp=x sender=system priority=LOW content=[Notice] All your subagents and background tasks have been stopped due to server restart.",
    );
    assert_eq!(
        agy_line(&restart, &mut cursor)[0].kind,
        EventKind::JobEnded {
            job_id: format!("{CONV}/task-2"),
            how: JobEnd::Stopped,
        }
    );
    assert!(!cursor.work_open());
}

#[test]
fn cold_cursor_recovers_explicit_task_end_without_prior_open_jobs() {
    use super::key;

    let mut cursor = cursor();
    assert!(!cursor.work_open());

    let cases = [
        (
            20,
            format!("{CONV}/task-2"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH \
                 content=Task id \"{CONV}/task-2\" finished with result:\n\
                 Command exited with code 0."
            ),
            JobEnd::Completed,
        ),
        (
            21,
            format!("{CONV}/task-3"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-3 priority=HIGH \
                 content=Task id \"{CONV}/task-3\" finished with result:\n\
                 Command exited with code 1."
            ),
            JobEnd::Failed,
        ),
        (
            22,
            format!("{CONV}/task-4"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-4 priority=HIGH \
                 content=Task id \"{CONV}/task-4\" failed with error: boom"
            ),
            JobEnd::Failed,
        ),
        (
            23,
            format!("{CONV}/task-5"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-5 priority=HIGH \
                 content=Task id \"{CONV}/task-5\" was canceled with result:\n\
                 Tool execution was canceled"
            ),
            JobEnd::Stopped,
        ),
        (
            24,
            format!("{CONV}/task-6"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-6 priority=HIGH \
                 content=Task id \"{CONV}/task-6\" stopped"
            ),
            JobEnd::Stopped,
        ),
        (
            25,
            format!("{CONV}/task-7"),
            format!(
                "[Message] timestamp=x sender={CONV}/task-7 priority=HIGH \
                 content=Task id \"{CONV}/task-7\" timed out after 300s"
            ),
            JobEnd::Expired,
        ),
    ];

    for (step, job_id, body, expected_how) in cases {
        let events = agy_line(&system(step, &body), &mut cursor);
        assert_eq!(events.len(), 1, "step {step} should emit JobEnded");
        assert_eq!(
            events[0].kind,
            EventKind::JobEnded {
                job_id: job_id.clone(),
                how: expected_how,
            }
        );
        assert_eq!(key(&events[0]), format!("{CONV}:{step}:job:{job_id}:ended"));
    }

    // Duplicate notice for an already-recovered cold task emits nothing.
    let dup = system(
        26,
        &format!(
            "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH \
             content=Task id \"{CONV}/task-2\" finished with result:\n\
             Command exited with code 0."
        ),
    );
    assert!(agy_line(&dup, &mut cursor).is_empty());
    assert!(!cursor.work_open());
}

#[test]
fn cold_cursor_ignores_still_running_and_unrelated_system_messages() {
    let mut cursor = cursor();
    assert!(!cursor.work_open());

    let ignored = [
        (
            10,
            format!(
                "[Message] timestamp=x sender={CONV}/task-8 priority=HIGH \
                 content=Background command is still running after 300s: sleep 600"
            ),
        ),
        (
            11,
            format!(
                "[Message] timestamp=x sender={CONV}/task-8 priority=HIGH \
                 content=Task id \"{CONV}/task-8\" is still running after 300s"
            ),
        ),
        (
            12,
            format!(
                "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender={SUB} priority=HIGH \
                 content=Done, I fixed the failed test.\n</SYSTEM_MESSAGE>"
            ),
        ),
        (
            13,
            "[Message] timestamp=x sender=peer-1 priority=HIGH content=build failed".to_string(),
        ),
        (
            14,
            format!(
                "[Message] timestamp=x sender={CONV}/task-2 priority=HIGH \
                 content=Task id \"{CONV}/task-9\" finished with result:\nCommand exited with code 0."
            ),
        ),
        (
            15,
            "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=system priority=LOW \
             content=Reminder: keep going.\n</SYSTEM_MESSAGE>"
                .to_string(),
        ),
    ];

    for (step, body) in ignored {
        let events = agy_line(&system(step, &body), &mut cursor);
        assert!(
            events.is_empty(),
            "step {step} should emit nothing, got {events:?}"
        );
    }
    assert!(!cursor.work_open());
}
