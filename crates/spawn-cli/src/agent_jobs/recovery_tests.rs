//! End-to-end PostgreSQL + git-mirror acceptance tests for issue #735:
//! transient 429 + Retry-After, hard quota pool cooldown (shared pool never
//! loops), auth failure / revocation (single re-auth trigger), node disconnect
//! dead-letter auto-recovery, non-zero exit without commits (never misclassified
//! as quota exhaustion), bounded retry with persisted wake across restart,
//! double-wake & late-old-lease deduplication, cancel/pause/human-takeover stop,
//! unknown side-effect verification guard, and primary-exhausted + fallback-succeeded
//! audit trail.

use spawn_core::grading::TaskDifficulty;
use spawn_core::node_proto::json::OrderedMap;
use spawn_core::node_proto::result::{AUTH_FAILURE, AUTH_REVOKED, RATE_LIMITED};
use spawn_core::task_recovery::{
    AttemptOutcome, HandlerKind, HumanDecisionReason, RecoveryPhase, TaskRecoveryState,
};

use super::*;
use crate::agent_jobs::recovery;

struct FaultSpec<'a> {
    case: &'a str,
    preset_id: &'a str,
    engine: &'a str,
    model: &'a str,
    wrapper_error: Option<&'a str>,
    exit_code: Option<i64>,
    timed_out: bool,
    env_pairs: Vec<(&'a str, &'a str)>,
}

fn stage_fault_job(world: &World, spec: FaultSpec<'_>) -> (i64, i64, String) {
    let mission = world
        .store
        .mission_add(spec.case, &json!([world.source]), "human")
        .expect("mission");
    let task = world
        .store
        .task_assign_routed(
            mission,
            "ephemeral",
            "r",
            "issue 735 work",
            "default",
            false,
            false,
            TaskDifficulty::L3,
            Some(spec.preset_id),
        )
        .expect("task");
    let remote = Remote {
        task,
        engine: spec.engine.to_string(),
        model: Some(spec.model.to_string()),
        attended_on: None,
        timeout_s: 600,
    };
    let said = dispatch(
        &world.store,
        &world.root(),
        &remote,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("delivered");
    let job = said["remote_job"].as_str().expect("job").to_string();
    let base_commit = world
        .store
        .remote_job(&job)
        .expect("job row")
        .expect("present")
        .base_commit
        .expect("base");
    world
        .admin()
        .execute(
            "update spawn_remote_jobs
                set state = 'completed', lease_epoch = 1, node_id = $2,
                    finished_at_ms = spawn_now_ms(),
                    result = jsonb_build_object('lease_epoch', 1),
                    result_sha256 = $3, log_sha256 = $3, log_bytes = 0
              where job_id = $1",
            &[&job, &world.node, &EMPTY_SHA256],
        )
        .expect("completed");
    let returned = spec
        .exit_code
        .map(|_| agent_return(&base_commit, &base_commit, &[], ""));
    let (mut m, log) = meta(&job, 1, returned);
    m.exit_code = spec.exit_code;
    m.timed_out = spec.timed_out;
    m.wrapper_error = spec.wrapper_error.map(str::to_string);
    if !spec.env_pairs.is_empty() {
        m.env = Some(OrderedMap(
            spec.env_pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ));
    }
    world.stage(&m, &log, &[]);
    (mission, task, job)
}

fn reopen_store(world: &World) -> PostgresStore {
    PostgresStore::connect_in_schema_with_options(
        world.schema.url(),
        &world.schema,
        &test_connect_options(),
    )
    .expect("restarted store")
}

#[test]
fn transient_429_respects_retry_after_cools_shared_pool_and_audits_primary_plus_fallback() {
    let world = World::new("r735_429_shared_pool", "Handle 429.");
    preset(&world.store, "agy-primary", "agy", "gemini-pro", 1);
    preset(&world.store, "agy-sibling", "agy", "gemini-flash", 2);
    preset(
        &world.store,
        "claude-backup",
        "claude",
        "claude-sonnet-4-6",
        5,
    );

    let (_, task, primary_job) = stage_fault_job(
        &world,
        FaultSpec {
            case: "429 shared pool",
            preset_id: "agy-primary",
            engine: "agy",
            model: "gemini-pro",
            wrapper_error: Some(RATE_LIMITED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("retry_after", "45")],
        },
    );

    let t0 = crate::grading::now_ms();
    assert_eq!(world.collect().len(), 1);
    assert_eq!(strikes(&world), 0, "429 must never strike the node");

    let c_primary = cooling(&world, "agy-primary").expect("primary cooled");
    let c_sibling = cooling(&world, "agy-sibling").expect("sibling cooled too");
    assert!((t0 + 40_000..=crate::grading::now_ms() + 50_000).contains(&c_primary));
    assert_eq!(c_primary, c_sibling, "entire shared pool cooled together");

    let (preset_now, engine_now, _, _, state_now) = routed_row(&world, task);
    assert_eq!(
        (preset_now.as_str(), engine_now.as_str(), state_now.as_str()),
        ("claude-backup", "claude", "delivered")
    );

    let queued = world.queued_agents();
    assert_eq!(queued.len(), 1);
    let fallback_job = queued[0].job_id.clone();
    let (base, head, bundle) = world.work();
    world
        .admin()
        .execute(
            "update spawn_remote_jobs
                set state = 'completed', lease_epoch = 1, node_id = $2,
                    finished_at_ms = spawn_now_ms(),
                    result = jsonb_build_object('lease_epoch', 1),
                    result_sha256 = $3, log_sha256 = $3, log_bytes = 0
              where job_id = $1",
            &[&fallback_job, &world.node, &EMPTY_SHA256],
        )
        .expect("complete fallback");
    let (fb_meta, fb_log) = meta(
        &fallback_job,
        1,
        Some(agent_return(&base, &head, &bundle, "fallback done")),
    );
    world.stage(&fb_meta, &fb_log, &bundle);
    let fb_collected = world.collect();
    assert!(matches!(fb_collected[0].1, Collected::Reported { task: t, .. } if t == task));

    let events = world
        .store
        .task_recovery_events(Some(task))
        .expect("events");
    let state = TaskRecoveryState::fold(&events);
    assert_eq!(state.phase, RecoveryPhase::Clear {});
    assert!(
        state
            .attempts
            .iter()
            .any(|a| a.job_id == primary_job && a.outcome == AttemptOutcome::RateLimited {})
    );
    assert!(
        state
            .attempts
            .iter()
            .any(|a| a.job_id == fallback_job && a.outcome == AttemptOutcome::Succeeded {})
    );
}

#[test]
fn nonzero_exit_no_commits_is_never_misclassified_as_quota_exhaustion() {
    let world = World::new("r735_exit_no_commits", "Plain exit.");
    preset(
        &world.store,
        "claude-only",
        "claude",
        "claude-sonnet-4-6",
        1,
    );

    let (_, _task, job) = stage_fault_job(
        &world,
        FaultSpec {
            case: "ordinary exit",
            preset_id: "claude-only",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: None,
            exit_code: Some(1),
            timed_out: false,
            env_pairs: vec![],
        },
    );
    let collected = world.collect();
    assert_eq!(collected.len(), 1);
    let Collected::Faulted { ref failure, .. } = collected[0].1 else {
        panic!("expected Faulted, got {:?}", collected[0].1);
    };
    assert_eq!(failure.evidence, "agent_failed_no_work");
    assert!(cooling(&world, "claude-only").is_none());
    let tracker = world.store.quota_pool_tracker().expect("tracker");
    assert!(tracker.get("pool:claude:default").is_none());
    assert_eq!(
        world
            .store
            .remote_job(&job)
            .expect("job")
            .expect("row")
            .state(),
        RemoteJobState::Queued,
    );
}

#[test]
fn consecutive_401_and_revocation_trigger_reauth_only_once() {
    let world = World::new("r735_auth_once", "Auth failure.");
    preset(
        &world.store,
        "claude-auth",
        "claude",
        "claude-sonnet-4-6",
        1,
    );
    let auth_alerts = || -> i64 {
        world
            .admin()
            .query_one(
                "select count(*) from spawn_alerts where kind = 'model_auth'",
                &[],
            )
            .expect("count")
            .get(0)
    };

    stage_fault_job(
        &world,
        FaultSpec {
            case: "401 first",
            preset_id: "claude-auth",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(AUTH_FAILURE),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("quota_pool", "pool:auth-test")],
        },
    );
    world.collect();
    assert_eq!(auth_alerts(), 0, "single 401 waits for consecutive 401");

    stage_fault_job(
        &world,
        FaultSpec {
            case: "401 second",
            preset_id: "claude-auth",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(AUTH_FAILURE),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("quota_pool", "pool:auth-test")],
        },
    );
    world.collect();
    assert_eq!(auth_alerts(), 1, "consecutive 401 triggers re-auth once");

    let (_, task3, _) = stage_fault_job(
        &world,
        FaultSpec {
            case: "revoked third",
            preset_id: "claude-auth",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(AUTH_REVOKED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("quota_pool", "pool:auth-test")],
        },
    );
    world.collect();
    assert_eq!(auth_alerts(), 1, "re-auth never fires twice for same pool");
    assert_eq!(strikes(&world), 0);

    let view = world
        .store
        .task_recovery_views()
        .expect("views")
        .remove(&task3)
        .expect("view");
    assert!(matches!(
        view.handler,
        HandlerKind::Human {
            reason: HumanDecisionReason::ReauthRequired { .. }
        }
    ));
}

#[test]
fn restart_under_bounded_retry_wakes_once_and_double_wake_or_late_old_lease_never_duplicates() {
    let world = World::new("r735_restart_wake", "Restart under bounded retry.");
    preset(&world.store, "only-pool", "claude", "claude-sonnet-4-6", 1);

    let (_, task, old_job) = stage_fault_job(
        &world,
        FaultSpec {
            case: "exhausted all",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(RATE_LIMITED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("retry_after", "30")],
        },
    );
    world.collect();

    let states = world.store.task_recovery_states().expect("states");
    let RecoveryPhase::ScheduledRetry {
        next_retry_at_ms, ..
    } = states.get(&task).expect("task state").phase
    else {
        panic!("expected ScheduledRetry");
    };

    let restarted = reopen_store(&world);
    assert!(
        recovery::wake_due_recoveries(
            &restarted,
            &world.root(),
            &world.lookup(),
            next_retry_at_ms - 1
        )
        .is_empty()
    );
    assert!(world.queued_agents().is_empty());

    let woken1 =
        recovery::wake_due_recoveries(&restarted, &world.root(), &world.lookup(), next_retry_at_ms);
    assert_eq!(woken1.len(), 1, "{woken1:?}");
    let jobs_after_1 = world.queued_agents();
    assert_eq!(jobs_after_1.len(), 1, "exactly one job queued");
    let new_job = jobs_after_1[0].job_id.clone();
    assert_ne!(new_job, old_job);

    let woken2 = recovery::wake_due_recoveries(
        &restarted,
        &world.root(),
        &world.lookup(),
        next_retry_at_ms + 500,
    );
    assert!(woken2.is_empty(), "double wake must be no-op: {woken2:?}");
    assert_eq!(world.queued_agents().len(), 1);

    let mut beat = agent_beat();
    beat["leases"] = json!([{ "job_id": old_job, "lease_epoch": 1 }]);
    let beat_ans = restarted
        .node_gw_beat(&world.node, BOOT, 99, &beat, |_| true)
        .expect("late beat")
        .answer;
    assert!(
        beat_ans["fenced"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v["job_id"] == old_job || v == &old_job)),
        "late old-lease heartbeat must fence stale job: {beat_ans}"
    );
    assert!(beat_ans["renewed"].as_array().is_none_or(Vec::is_empty));
    assert_eq!(beat_ans["grants"].as_array().map_or(0, Vec::len), 1);
    assert_eq!(
        beat_ans["grants"][0]["job_id"].as_str(),
        Some(new_job.as_str())
    );

    let late_res = restarted
        .node_gw_result(&world.node, &old_job, 1, &json!({"v": 1}), |_| true)
        .expect("gw result call");
    assert!(
        !late_res.answer,
        "stale old-lease result must not overwrite replacement job"
    );
    assert_eq!(
        restarted
            .task_remote_facts(task)
            .expect("facts")
            .expect("row")["remote_job"]
            .as_str(),
        Some(new_job.as_str())
    );
}

#[test]
fn unknown_side_effect_asks_verification_across_restart() {
    let world = World::new("r735_unknown_verify", "Unknown side effects.");
    preset(&world.store, "only-pool", "claude", "claude-sonnet-4-6", 1);

    let (_, task_unknown, _) = stage_fault_job(
        &world,
        FaultSpec {
            case: "unknown outcome",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: None,
            exit_code: None,
            timed_out: true,
            env_pairs: vec![("side_effect_state", "unknown")],
        },
    );
    world.collect();
    let restarted = reopen_store(&world);
    let view = restarted
        .task_recovery_views()
        .expect("views")
        .remove(&task_unknown)
        .expect("view");
    assert!(matches!(
        view.phase,
        RecoveryPhase::NeedsVerification { .. }
    ));
    assert_eq!(
        view.handler,
        HandlerKind::Human {
            reason: HumanDecisionReason::VerifySideEffect {}
        }
    );
    let woken = recovery::wake_due_recoveries(
        &restarted,
        &world.root(),
        &world.lookup(),
        crate::grading::now_ms() + 3_600_000,
    );
    assert!(
        woken.is_empty(),
        "unknown side-effect must never blind replay"
    );
    assert!(world.queued_agents().is_empty());
}

#[test]
fn takeover_pause_cancel_stop_redispatch_and_disconnect_escalates_at_cap() {
    let world = World::new("r735_control_stop", "Control stops & disconnect cap.");
    preset(&world.store, "only-pool", "claude", "claude-sonnet-4-6", 1);
    let restarted = reopen_store(&world);

    let (_, task_takeover, _) = stage_fault_job(
        &world,
        FaultSpec {
            case: "takeover stop",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(RATE_LIMITED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("retry_after", "10")],
        },
    );
    world.collect();
    restarted
        .record_task_human_takeover(
            task_takeover,
            "owner",
            "human handling",
            crate::grading::now_ms(),
        )
        .expect("takeover");

    let (mission_paused, _, _) = stage_fault_job(
        &world,
        FaultSpec {
            case: "pause stop",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(RATE_LIMITED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("retry_after", "10")],
        },
    );
    world.collect();
    restarted
        .mission_pause(mission_paused, Some("paused by owner"))
        .expect("pause");

    let (_, task_cancelled, _) = stage_fault_job(
        &world,
        FaultSpec {
            case: "cancel stop",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: Some(RATE_LIMITED),
            exit_code: None,
            timed_out: false,
            env_pairs: vec![("retry_after", "10")],
        },
    );
    world.collect();
    restarted.task_cancel(task_cancelled).expect("cancel");

    assert!(
        recovery::wake_due_recoveries(
            &restarted,
            &world.root(),
            &world.lookup(),
            crate::grading::now_ms() + 120_000
        )
        .is_empty()
    );
    assert!(world.queued_agents().is_empty());
}

#[test]
fn node_disconnect_dead_letter_escalates_at_retry_cap() {
    let world = World::new("r735_disconnect_cap", "Disconnect dead-letter cap.");
    preset(&world.store, "only-pool", "claude", "claude-sonnet-4-6", 1);
    let restarted = reopen_store(&world);
    let (_, task_disc, job_disc) = stage_fault_job(
        &world,
        FaultSpec {
            case: "node disconnect",
            preset_id: "only-pool",
            engine: "claude",
            model: "claude-sonnet-4-6",
            wrapper_error: None,
            exit_code: None,
            timed_out: false,
            env_pairs: vec![],
        },
    );
    world
        .admin()
        .execute(
            "update spawn_remote_jobs
                set state = 'dead_letter', attempts = max_attempts,
                    node_id = null, finished_at_ms = spawn_now_ms()
              where job_id = $1",
            &[&job_disc],
        )
        .expect("dead_letter");
    let zero_cap = |k: &str| (k == recovery::MAX_RECOVERY_RETRIES_ENV).then(|| "0".to_string());
    recovery::reconcile_dead_letter_recoveries(&restarted, &zero_cap, crate::grading::now_ms());
    let disc_view = restarted
        .task_recovery_views()
        .expect("views")
        .remove(&task_disc)
        .expect("disc view");
    assert!(matches!(disc_view.phase, RecoveryPhase::Escalated { .. }));
    assert_eq!(
        disc_view.handler,
        HandlerKind::Human {
            reason: HumanDecisionReason::RetriesExhausted {}
        }
    );
}
