#![cfg(test)]

use super::super::state::Recovery;
use super::super::step::visit_pass_rows;
use serde_json::json;

/// The loop's next pass reads again although the log did not move only
/// while a wait is open, a revival is pending or an outage is pending:
/// with none, the recovery waits for the log (an idle pass costs the
/// watermark read alone), and a pending revival is never lost to its
/// backoff.
#[test]
fn the_loop_re_reads_for_a_wait_a_pending_revival_or_an_outage() {
    let mut state = Recovery::new();
    assert_eq!(state.next_due(10_000, 1_000), None, "nothing to read for");
    state.open_waits = true;
    assert_eq!(
        state.next_due(10_000, 1_000),
        Some(11_000),
        "a wait's cause is re-read every probe"
    );
    state.open_waits = false;
    state.pending_due = Some(4_000);
    assert_eq!(
        state.next_due(10_000, 2_000),
        Some(4_000),
        "a revival behind its backoff runs when it is due"
    );
    state.pending_due = None;
    state.failed(1_000, "the database is unreachable");
    assert!(state.outage_pending(), "the first good pass records it");
    assert_eq!(state.next_due(10_000, 2_000), Some(2_000), "at once");
}

/// While a disk_full wait is open the free space is read again every
/// `SPAWN_RECOVER_PROBE_SECS` (the soak's 2 s), not once a minute: the
/// loop's next pass is due at the probe, and the clear is that reading.
#[test]
fn a_disk_wait_is_re_read_every_probe_not_once_a_minute() {
    let mut state = Recovery::new();
    state.open_waits = true;
    let now = 1_000_000;
    assert_eq!(
        state.next_due(2_000, now),
        Some(now + 2_000),
        "the wait's cause is re-read at the probe"
    );
}

#[test]
fn malformed_facts_row_skips_only_affected_session_with_sanitized_log() {
    let healthy = |session: &str| {
        Ok(json!({
            "session_id": session,
            "agent_id": format!("agent_{session}"),
            "execution": {
                "id": format!("exec_{session}"),
                "started_at_ms": 1_000,
            },
        }))
    };
    let malformed = Ok(json!({
        "session_id": "bad_session",
        "agent_id": "agent_bad",
        "execution": {
            "id": "exec_bad",
            "started_at_ms": 1_000,
            "ended_at_ms": 2_000,
            "cause": "sk-live-secret-do-not-echo",
            "end_event_id": 55,
        },
    }));
    let mut lines = Vec::new();
    let mut visited = Vec::new();
    let outcome = visit_pass_rows(
        vec![
            ("healthy_1".to_string(), healthy("healthy_1")),
            ("bad_session".to_string(), malformed),
            ("healthy_2".to_string(), healthy("healthy_2")),
        ],
        &mut lines,
        |row| {
            visited.push(row.session_id.clone());
            Ok(vec![format!("ok: {}", row.session_id)])
        },
    );
    assert_eq!(outcome, Ok(()));
    assert_eq!(visited, ["healthy_1", "healthy_2"]);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "ok: healthy_1");
    assert!(
        lines[1].contains("bad_session") && !lines[1].contains("sk-live-secret-do-not-echo"),
        "skip line must name session and redact raw value: {}",
        lines[1]
    );
    assert_eq!(lines[2], "ok: healthy_2");

    // Store/transport failures still propagate for outage backoff and handling.
    let mut err_lines = Vec::new();
    let transport_err = visit_pass_rows(
        vec![("s1".to_string(), Err("connection refused".to_string()))],
        &mut err_lines,
        |_row| Ok(Vec::new()),
    );
    assert_eq!(transport_err, Err("connection refused".to_string()));
}
