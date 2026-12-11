#![cfg(test)]

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::coord_records::{contracted, decided, drifted};
use super::{
    ControlRecord, ControlRecordError, ControlRecordKind, GradingRecord, GradingRecordKind,
};

fn sample_control_payloads() -> Vec<Value> {
    let sha_a = "a".repeat(40);
    let sha_b = "b".repeat(40);
    vec![
        json!({"type": "mission.added", "id": 1, "text": "ship", "origin": "human", "sources": ["/tmp/repo"]}),
        json!({"type": "mission.configured", "id": 1, "gate": "/tmp/gate.sh", "accept": "gate", "budget": {"tool_calls": 5}, "objectives": null, "node_labels": ["data:langlogic", "linux"]}),
        json!({"type": "mission.closed", "id": 1, "state": "done", "summary": "ok"}),
        json!({"type": "mission.halted", "id": 1, "reason": "main moved", "cause": "main_moved", "source": "/tmp/repo", "from": sha_a, "to": sha_b}),
        json!({"type": "mission.resumed", "id": 1, "by": "human", "halt": 42, "key": "res-1"}),
        json!({"type": "mission.paused", "id": 1, "reason": "maintenance"}),
        json!({"type": "mission.unpaused", "id": 1, "pause_event": 99}),
        json!({"type": "task.assigned", "id": 10, "mission_id": 1, "kind": "ephemeral", "agent_id": "agent_w_10", "session_id": "session_w_10", "brief": "do it", "model": "default", "created_by": "human", "difficulty": "l2", "preset_id": "neon"}),
        json!({"type": "task.delivered", "id": 10, "command_id": 50}),
        json!({"type": "task.reported", "id": 10, "report": "done", "commit": sha_a}),
        json!({"type": "task.report_unfinished", "id": 10, "revision": 0, "digest": "deadbeef", "markers": [{"line": 3}], "note": "finish todo", "command_id": 51}),
        json!({"type": "task.fork_failed", "id": 10, "from": 9, "commit": sha_a, "error": "git error"}),
        json!({"type": "task.reviewed", "id": 10, "accepted": false, "note": "fix bug", "revision": 0}),
        json!({"type": "task.rerouted", "id": 10, "preset_id": "fibble", "model": "default", "from_preset_id": "neon", "revision": 1, "routed_difficulty": "l3", "execution_profile": "heavy"}),
        json!({"type": "task.restarted", "task": 10, "session_id": "session_w_10", "agent_id": "agent_w_10", "execution_id": "exec-1", "by": "human", "reason": "wedged", "n": 1}),
        json!({"type": "task.cancelled", "id": 10, "by": "human", "reason": "no longer needed"}),
        json!({"type": "task.stolen", "id": 10, "from_session": "session_r_a", "from_agent": "agent_r_a", "to_session": "session_r_b", "to_agent": "agent_r_b", "pool": "workers", "by": "spawn-dispatch", "queued_since_ms": 1000}),
        json!({"type": "task.aborted", "id": 10, "reason": "stale limit"}),
        json!({"type": "task.over_budget", "id": 10, "reason": "exceeded", "tool_calls": 6, "budget": {"tool_calls": 5}}),
        json!({"type": "task.gated", "id": 10, "verdict": "accepted", "class": "code", "revision": 1, "base": sha_a, "candidate": sha_b}),
        json!({"type": "task.shadow_gated", "id": 10, "runner": "shadow-1", "revision": 1, "verdict": "accepted", "inputs": {"base": sha_a}, "unequal": [], "agrees": true}),
        json!({"type": "task.held", "id": 10, "hold": 77, "source": "/tmp/repo"}),
        json!({"type": "task.released", "id": 10, "by": "human", "reason": "flaky fixed"}),
        json!({"type": "task.landed", "id": 10, "from": sha_a, "to": sha_b, "missions": [2]}),
        json!({"type": "resident.proposed", "name": "core", "charter": "own core", "proposed_by": "human", "pool": "workers"}),
        json!({"type": "resident.approved", "name": "core"}),
        json!({"type": "resident.retired", "name": "core"}),
        json!({"type": "objective.solved", "id": 1, "objective": 12, "task": 10, "scenario": "012.sh", "base": sha_a}),
        json!({"type": "objective.verified", "mission": 1, "objective": 12, "by": "owner", "how": "live curl", "result": "pass"}),
        json!({"type": "objective.retired", "id": 1, "objective": 13, "kind": "obsolete", "by": "owner", "reason": "superseded"}),
        json!({"type": "source.moved", "source": "/tmp/repo", "from": sha_a, "to": sha_b, "by": "human", "missions": [1]}),
        json!({"type": "source.held", "source": "/tmp/repo", "main": sha_a, "by": "human", "bound_s": 60, "expires_ms": 9000}),
        json!({"type": "source.released", "source": "/tmp/repo", "hold": 77, "by": "human"}),
        json!({"type": "source.hold_expired", "source": "/tmp/repo", "hold": 77, "expires_ms": 9000, "waiting": [10]}),
        json!({"type": "source.push_requested", "source": "/tmp/repo", "commit": sha_b, "ref": format!("refs/spawn-owner/{sha_b}"), "by": "human", "gated": true}),
        json!({"type": "source.push_refused", "request": 88, "reason": "conflict", "source": "/tmp/repo", "commit": sha_b}),
        json!({"type": "source.push_no_verdict", "request": 88, "reason": "host fault"}),
        json!({"type": "source.main_red", "source": "/tmp/repo", "main": sha_a, "scenario": "check-a.sh", "failures": ["001"], "task": 10, "alert": true}),
        json!({"type": "source.main_probe", "source": "/tmp/repo", "main": sha_a, "task": 10, "probe_ms": 60000}),
        json!({"type": "source.main_green", "source": "/tmp/repo", "scenario": "check-a.sh", "main": sha_b, "since_ms": 1000, "red_main": sha_a}),
        json!({"type": "integrator.started", "pid": 123, "ppid": 1, "parent_comm": "init", "ancestors": [{"pid": 1, "comm": "init"}], "cwd": "/tmp", "cgroup": "/user.slice", "gate": "/tmp/g.sh", "gate_from_env": false, "root": "/tmp", "once": true}),
        json!({"type": "integrator.draining", "bound_s": 300, "gates": [10]}),
        json!({"type": "integrator.drained", "bound_s": 300}),
        json!({"type": "integrator.drain_expired", "bound_s": 300, "gates": [10]}),
        json!({"type": "host.disk", "path": "/tmp", "state": "low", "free_bytes": 1024}),
        json!({"type": "host.storage", "archive_bytes": 10, "archive_files": 1, "projects_bytes": 20, "projects_files": 2}),
        json!({"type": "host.core_lines", "values": {"spawn_core": 500}}),
        json!({"type": "host.storage_bytes", "sources": {"pg": {"bytes": 4096}}}),
        json!({"type": "host.judge", "judge": "jev", "state": "down", "error": "timeout", "first_failed_ms": 100}),
        json!({"type": "host.gc", "dry_run": false, "active_bridges": 0, "stale_shards": 1, "expired_queue_leases": 0, "deleted_queue_rows": 3, "deleted_remote_jobs": 4, "node_sweep": {"waiting": 0, "fenced": 0, "lost": 0}}),
        json!({"type": "host.messages_marked", "started_at_ms": 100}),
        json!({"type": "host.loop_started", "boot_id": "boot-1", "started_at_ms": 100}),
        json!({"type": "execution.interrupted", "agent_id": "a", "session_id": "s", "execution_id": "e", "cause": "stopped", "path": "final", "attempt": 1, "evidence": {}, "due_ms": null}),
        json!({"type": "execution.cleared", "execution_id": "e", "session_id": "s", "cause": "model_unavailable", "waited_ms": 500}),
        json!({"type": "alert.fired", "key": "k1", "kind": "disk_low", "subject": "host", "text": "low"}),
        json!({"type": "alert.updated", "key": "k1", "kind": "unverified_landings", "subject": "host", "text": "2"}),
        json!({"type": "alert.judged", "key": "k1", "verdict": "right"}),
        json!({"type": "alert.cleared", "key": "k1", "kind": "disk_low", "subject": "host"}),
        json!({"type": "deploy.finished", "ok": true, "head": sha_a, "by": "owner", "reason": ""}),
        json!({"type": "backup.dumped", "keys": ["pg/a.dump"], "bytes": 100}),
        json!({"type": "backup.bundled", "kind": "full", "base_event_id": null, "keys": []}),
        json!({"type": "backup.verified", "ok": true, "reason": ""}),
        json!({"type": "backup.stored", "area": "sessions", "host": "h", "account": "a", "manifest": "m", "files": 1, "unchanged": 0, "grown": 0, "whole": 1, "segments_written": 1, "segments_found": 0, "bytes_written": 10}),
        json!({"type": "backup.drilled.transcripts", "ok": true, "reason": "", "bundle": "b", "bundle_event_id": 1, "mismatches": 0, "duration_ms": 5}),
        json!({"type": "backup.drilled.missions", "ok": true, "reason": "", "bundle": "b", "bundle_event_id": 1, "mismatches": 0, "duration_ms": 5}),
        json!({"type": "backup.drilled.controllers", "ok": false, "reason": "fail", "bundle": "b", "bundle_event_id": 1, "mismatches": 1, "duration_ms": 5}),
        json!({"type": "backup.drilled.sync", "ok": true, "reason": "", "bundle": "b", "bundle_event_id": 1, "mismatches": 0, "duration_ms": 5}),
        json!({"type": "legacy.imported", "table": "mission_missions", "row": {"id": 1, "text": "old"}}),
        json!({"type": "follow_up.set", "id": 701, "session_id": "session_follow_1", "key": "reminder:abc", "due_ms": 1_700_000_000_000_i64, "note": "remind owner", "set_by": "human"}),
        json!({"type": "follow_up.cancelled", "id": 701, "by": "human"}),
        json!({"type": "follow_up.told", "id": 701, "command_id": 42}),
        contracted(),
        drifted(),
        decided(),
    ]
}

#[test]
fn every_control_and_grading_variant_round_trips_and_covers_all_kinds() {
    let samples = sample_control_payloads();
    assert_eq!(ControlRecord::ALL_KINDS.len(), ControlRecordKind::ALL.len());
    let mut seen = BTreeSet::new();
    for payload in &samples {
        let parsed = ControlRecord::from_value_strict(payload).expect("strict parse");
        seen.insert(parsed.kind_str());
        let wire = parsed.to_value().expect("serialize");
        let reparsed = ControlRecord::from_value(&wire).expect("reparse");
        assert_eq!(reparsed, parsed);
    }
    let expected: BTreeSet<&str> = ControlRecord::ALL_KINDS.iter().copied().collect();
    assert_eq!(seen, expected, "every ControlRecord kind must be covered");

    let grading_samples = [
        json!({"type": "preset.registered", "preset_id": "neon", "engine_label": "agy", "model_label": "neon", "model_profile": "default", "cost_rank": 1, "execution_profile": "standard"}),
        json!({"type": "preset.onboarded", "preset_id": "neon", "from_state": "unexamined", "to_state": "active", "to_grade": "l2", "passed": 4, "total": 4, "failed_cases": [], "suite": "evals"}),
        json!({"type": "preset.regraded", "preset_id": "neon", "decision": "demote", "from_grade": "l3", "to_grade": "l2", "from_state": "active", "to_state": "demoted", "first_pass": 1, "total": 5}),
        json!({"type": "preset.grade_locked", "preset_id": "neon", "from_grade": null, "to_grade": "l2", "from_state": "active", "to_state": "active"}),
        json!({"type": "preset.state_changed", "preset_id": "neon", "from_state": "active", "to_state": "disabled"}),
        json!({"type": "preset.cooling", "preset_id": "neon", "cooling_until_ms": 1_797_010_000_000_i64, "reason": "quota_exhausted"}),
    ];
    let mut seen_grading = BTreeSet::new();
    for payload in &grading_samples {
        let parsed = GradingRecord::from_value_strict(payload).expect("strict grading parse");
        seen_grading.insert(parsed.kind_str());
        let wire = parsed.to_value().expect("serialize grading");
        assert_eq!(GradingRecord::from_value(&wire).expect("reparse"), parsed);
    }
    assert_eq!(seen_grading.len(), GradingRecordKind::ALL.len());
    let expected_grading: BTreeSet<&str> = GradingRecord::ALL_KINDS.iter().copied().collect();
    assert_eq!(seen_grading, expected_grading);
}

#[test]
fn invalid_and_invariant_violating_records_are_rejected() {
    assert_eq!(
        ControlRecord::from_value(&json!(42)),
        Err(ControlRecordError::NotAnObject)
    );
    assert_eq!(
        ControlRecord::from_value(&json!({"id": 1})),
        Err(ControlRecordError::MissingType)
    );
    assert_eq!(
        ControlRecord::from_value(&json!({"type": "future.unknown"})),
        Err(ControlRecordError::UnknownKind(
            "future.unknown".to_string()
        ))
    );
    assert!(matches!(
        ControlRecord::from_value(
            &json!({"type": "task.delivered", "id": "not-an-int", "command_id": 1})
        ),
        Err(ControlRecordError::Deserialize { .. })
    ));
    assert!(matches!(
        ControlRecord::from_value_strict(&json!({
            "type": "task.gated", "id": 1, "verdict": "accepted", "class": "infrastructure"
        })),
        Err(ControlRecordError::Invariant { .. })
    ));
    assert!(matches!(
        ControlRecord::from_value_strict(&json!({
            "type": "deploy.finished", "ok": true, "head": "a".repeat(40),
            "by": "owner", "reason": "", "unexpected": 1
        })),
        Err(ControlRecordError::UnexpectedFields { .. })
    ));
    assert!(matches!(
        ControlRecord::from_value_strict(&json!({
            "type": "execution.interrupted", "agent_id": "a", "session_id": "s",
            "execution_id": "e", "cause": "stopped", "path": "final",
            "attempt": 1, "evidence": {}, "due_ms": 123
        })),
        Err(ControlRecordError::Invariant { .. })
    ));
}

#[test]
fn compat_parser_preserves_legacy_strings_and_future_kinds() {
    let legacy = json!({"type": "task.delivered", "id": "77", "command_id": "9"});
    assert!(ControlRecord::from_value(&legacy).is_err());
    let compat = ControlRecord::from_value_compat(&legacy).expect("compat parse");
    let super::CompatControlRecord::Known(rec) = compat else {
        panic!("expected Known, got {compat:?}");
    };
    let ControlRecord::TaskDelivered(d) = *rec else {
        panic!("unexpected variant: {rec:?}");
    };
    assert_eq!(d.id, 77);
    assert_eq!(d.command_id, Some(9));

    let future = ControlRecord::from_value_compat(&json!({"type": "restore.drilled", "ok": true}))
        .expect("unknown future allowed only in compat mode");
    assert!(matches!(future, super::CompatControlRecord::Unknown { .. }));

    let sha_a = "a".repeat(40);
    let sha_b = "b".repeat(40);
    let moved_ints = json!({"type": "source.moved", "source": "/s", "from": sha_a, "to": sha_b, "missions": [1, 2]});
    let moved_strs = json!({"type": "source.moved", "source": "/s", "from": sha_a, "to": sha_b, "missions": ["1", "2"], "clear": ["3"]});
    let p_ints = ControlRecord::from_value(&moved_ints).expect("int missions");
    let p_strs = ControlRecord::from_value(&moved_strs).expect("str missions");
    assert!(
        matches!(p_ints, ControlRecord::SourceMoved(ref m) if m.missions.as_deref() == Some(&[1, 2]))
    );
    assert!(
        matches!(p_strs, ControlRecord::SourceMoved(ref m) if m.missions.as_deref() == Some(&[1, 2]) && m.clear.as_deref() == Some(&[3]))
    );
}
