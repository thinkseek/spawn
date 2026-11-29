#![cfg(test)]

use super::super::Cause;
use super::super::Path;
use super::super::rows::Executed;
use super::super::schedule::{
    counts_as_failure, disk_cleared, effective_floor_bytes, key, model_due, model_resumes,
    resume_due, resume_failed, way,
};
use serde_json::json;

#[test]
fn the_first_resume_is_due_at_once_then_doubles_to_its_cap() {
    assert_eq!(resume_due(10_000, 0, None, 5_000), 5_000);
    assert_eq!(resume_due(10_000, 1, Some(1_000), 0), 1_000 + 20_000);
    assert_eq!(resume_due(10_000, 2, Some(1_000), 0), 1_000 + 40_000);
    assert_eq!(resume_due(10_000, 3, Some(1_000), 0), 1_000 + 80_000);
    // 64 x the base: 640 s by default.
    assert_eq!(resume_due(10_000, 4, Some(0), 0), 160_000);
    assert_eq!(resume_due(10_000, 64, Some(0), 0), 640_000);
    assert_eq!(resume_due(10_000, 500, Some(0), 0), 640_000);
}

#[test]
fn the_model_retry_doubles_to_its_cap_and_waits_for_a_named_time() {
    assert_eq!(model_due(60_000, 1, 0, None), 60_000);
    assert_eq!(model_due(60_000, 2, 0, None), 120_000);
    assert_eq!(model_due(60_000, 3, 0, None), 240_000);
    // 4 x the base: 4 minutes, forever after.
    assert_eq!(model_due(60_000, 4, 0, None), 240_000);
    assert_eq!(model_due(60_000, 9, 0, None), 240_000);
    // A named time later than the backoff wins; an earlier one does not.
    assert_eq!(model_due(60_000, 1, 0, Some(900_000)), 900_000);
    assert_eq!(model_due(60_000, 4, 0, Some(1_000)), 240_000);
}

#[test]
fn a_resume_that_made_progress_did_not_fail() {
    // Ended at once, before any tool call or turn: a failed resume.
    assert!(resume_failed(Some(3_000), false));
    // Worked for 20 s and was killed: it made progress, and a revival
    // that made progress succeeded.
    assert!(!resume_failed(Some(20_000), true));
    assert!(!resume_failed(Some(3_000), true));
    // Stayed up past a minute.
    assert!(!resume_failed(Some(90_000), false));
    // Still running.
    assert!(!resume_failed(None, false));
}

#[test]
fn three_failed_resumes_hand_off_and_final_is_never_revived() {
    for failures in 0..3 {
        let (path, evidence) = way(Cause::Crashed, true, failures);
        assert_eq!(path, Path::Resume, "{failures} failed resumes");
        assert!(evidence.is_empty());
    }
    let (path, evidence) = way(Cause::Crashed, true, 3);
    assert_eq!(path, Path::Handoff);
    assert_eq!(evidence["resumes_failed"], json!(3));
    // Nothing to resume: a new native session.
    let (path, evidence) = way(Cause::Crashed, false, 0);
    assert_eq!(path, Path::Handoff);
    assert_eq!(evidence["native"], json!("none"));
    // Each cause's own way.
    assert_eq!(way(Cause::ContextExhausted, true, 0).0, Path::Handoff);
    assert_eq!(way(Cause::Budget, true, 0).0, Path::Handoff);
    for wait in [
        Cause::ModelUnavailable,
        Cause::ModelAuth,
        Cause::DatabaseUnavailable,
        Cause::DiskFull,
    ] {
        assert_eq!(way(wait, true, 0).0, Path::Wait);
    }
    assert_eq!(way(Cause::Stopped, true, 0).0, Path::Final);
}

#[test]
fn the_disk_wait_clears_at_the_floor() {
    let floor = 1024 * 1024 * 1024;
    assert!(!disk_cleared(floor - 1, floor));
    assert!(disk_cleared(floor, floor));
    assert!(disk_cleared(floor * 2, floor));
}

#[test]
fn an_attempt_names_its_interruption_and_no_other() {
    // The keys of one execution's interruptions differ, whatever their
    // causes (a model wait, a database outage, a host restart).
    let keys: Vec<String> = (1..=3).map(|attempt| key("exec_7", attempt)).collect();
    assert_eq!(
        keys,
        ["recover-exec_7-1", "recover-exec_7-2", "recover-exec_7-3"]
    );
    assert_ne!(key("exec_7", 1), key("exec_8", 1));
    assert_ne!(key("exec_7", 1), key("exec_77", 1));
}

#[test]
fn a_pass_that_only_could_not_reach_its_database_counts_toward_nothing() {
    let dark = vec![format!(
        "{}: connection closed",
        spawn_core::port::UNREACHABLE
    )];
    assert!(!counts_as_failure(&dark));
    let mixed = vec![
        dark[0].clone(),
        "storage backend failure: permission denied (42501)".to_string(),
    ];
    assert!(counts_as_failure(&mixed));
    assert!(counts_as_failure(&[
        "storage backend failure: something".to_string()
    ]));
}

fn executed(id: &str, key: &str, progress: bool, last_cause: Option<Cause>) -> Executed {
    Executed {
        id: id.to_string(),
        started_at_ms: 0,
        ended_at_ms: Some(5_000),
        progress,
        key: key.to_string(),
        last_cause,
    }
}

/// Objective 39: the resumes in a row of an execution that ended on a
/// transient model error are counted back from the current execution
/// across the session's executions; a revived execution that made
/// progress, or one a person started, ends the run.
#[test]
fn model_resumes_count_the_run_of_revivals_after_transient_ends() {
    let unavailable = Some(Cause::ModelUnavailable);
    let chain = [
        executed("exec_1", "dispatch-task-7", false, unavailable),
        executed("exec_2", "recover-exec_1-1", false, unavailable),
        executed("exec_3", "recover-exec_2-1", false, unavailable),
    ];
    assert_eq!(model_resumes(&chain, "exec_1"), 0);
    assert_eq!(model_resumes(&chain, "exec_2"), 1);
    assert_eq!(model_resumes(&chain, "exec_3"), 2);
    assert_eq!(model_resumes(&chain, "exec_9"), 0, "an unknown execution");
    // A retry of a failed revival is a revival too.
    let retried = [
        executed("exec_1", "dispatch-task-7", false, unavailable),
        executed("exec_2", "recover-exec_1-1-r1", false, unavailable),
    ];
    assert_eq!(model_resumes(&retried, "exec_2"), 1);
    // A revived execution that made progress resets the count.
    let answered = [
        executed("exec_1", "dispatch-task-7", false, unavailable),
        executed("exec_2", "recover-exec_1-1", true, unavailable),
        executed("exec_3", "recover-exec_2-1", false, unavailable),
    ];
    assert_eq!(model_resumes(&answered, "exec_3"), 1);
    assert_eq!(model_resumes(&answered, "exec_2"), 0);
    // A resume by a person starts a new run.
    let by_person = [
        executed("exec_1", "recover-exec_0-1", false, unavailable),
        executed("exec_2", "bb-resume-1", false, unavailable),
        executed("exec_3", "recover-exec_2-1", false, unavailable),
    ];
    assert_eq!(model_resumes(&by_person, "exec_3"), 1);
    // A crash's resume is no model retry.
    let crashed = [
        executed("exec_1", "dispatch-task-7", false, Some(Cause::Crashed)),
        executed("exec_2", "recover-exec_1-1", false, unavailable),
    ];
    assert_eq!(model_resumes(&crashed, "exec_2"), 0);
}

#[test]
fn a_resume_counts_as_failed_only_when_it_died_young_without_progress() {
    let young = Executed {
        id: "exec_1".to_string(),
        started_at_ms: 1_000,
        ended_at_ms: Some(4_000),
        progress: false,
        key: "recover-exec_1-1".to_string(),
        last_cause: None,
    };
    assert!(resume_failed(
        young.ended_at_ms.map(|ended| ended - young.started_at_ms),
        young.progress
    ));
    let worked = Executed {
        progress: true,
        ..young
    };
    assert!(!resume_failed(
        worked.ended_at_ms.map(|ended| ended - worked.started_at_ms),
        worked.progress
    ));
}

#[test]
fn effective_floor_scales_on_thin_hosts_and_keeps_full_default_on_large_disks() {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    let defaults = crate::disk::Thresholds {
        warn: 20 * GIB,
        floor: 2 * GIB,
    };

    // Thin-host tmpfs (e.g. 480 MiB /tmp): proportional 1/10 floor = 48 MiB,
    // so 400 MiB free does NOT fail as below-floor and 48 MiB clears a wait.
    let thin_floor = effective_floor_bytes(defaults, Some(480 * MIB));
    assert_eq!(thin_floor, 48 * MIB);
    assert!(!disk_cleared(thin_floor - 1, thin_floor));
    assert!(disk_cleared(thin_floor, thin_floor));
    assert!(disk_cleared(400 * MIB, thin_floor));

    // Guardrails on tiny volumes and explicit disabled floor (= 0).
    assert_eq!(effective_floor_bytes(defaults, Some(100 * MIB)), 16 * MIB);
    assert_eq!(effective_floor_bytes(defaults, Some(32 * MIB)), 8 * MIB);
    let disabled = crate::disk::Thresholds { warn: 0, floor: 0 };
    assert_eq!(effective_floor_bytes(disabled, Some(480 * MIB)), 0);

    // Large-disk hosts (>= 100 GiB) keep the full 2 GiB default floor.
    for large_total in [100 * GIB, 500 * GIB] {
        let floor = effective_floor_bytes(defaults, Some(large_total));
        assert_eq!(floor, 2 * GIB);
        assert!(!disk_cleared(floor - 1, floor));
        assert!(disk_cleared(floor, floor));
    }

    // Unknown / zero capacity falls back cleanly to the configured floor.
    assert_eq!(effective_floor_bytes(defaults, None), 2 * GIB);
    assert_eq!(effective_floor_bytes(defaults, Some(0)), 2 * GIB);

    // Matches disk::Monitor's Thresholds::effective_for on an actual filesystem.
    let temp_space = crate::disk::space(&std::env::temp_dir()).expect("statvfs TMPDIR");
    let total = (temp_space.total > 0).then_some(temp_space.total);
    let monitor = crate::disk::Monitor::with(Vec::new(), defaults);
    assert_eq!(
        effective_floor_bytes(monitor.thresholds(), total),
        defaults.effective_for(total).floor
    );
}
