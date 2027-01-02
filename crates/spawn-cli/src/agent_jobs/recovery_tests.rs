//! Remote agent durable recovery contract matrix (#735): bounded retry cap,
//! shared quota-pool key derivation, and fault classification.

use spawn_core::event::ModelProfile;
use spawn_core::grading::{ExecutionProfile, GradedPreset, PresetState};
use spawn_core::node_proto::result::{AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED};
use spawn_core::task_recovery::{
    DEFAULT_MAX_AUTO_RETRIES, FaultHints, PoolAdmission, PoolTracker, PoolWaitReason,
    QuotaPoolEvent, RemoteFaultKind, classify_remote_fault,
};

use super::{JOB, sample_meta};
use crate::agent_jobs::recovery;

#[test]
fn recovery_retry_cap_quota_pool_and_fault_classification_contract() {
    assert_eq!(
        recovery::max_auto_recovery_retries_from(&|_| None),
        DEFAULT_MAX_AUTO_RETRIES
    );
    assert_eq!(
        recovery::max_auto_recovery_retries_from(
            &|k| (k == recovery::MAX_RECOVERY_RETRIES_ENV).then(|| "7".into())
        ),
        7
    );
    assert_eq!(
        recovery::max_auto_recovery_retries_from(&|_| Some("not-a-number".into())),
        DEFAULT_MAX_AUTO_RETRIES
    );

    let preset = GradedPreset {
        preset_id: "agy-pro".into(),
        engine_label: "agy".into(),
        model_label: "gemini-pro".into(),
        model_profile: ModelProfile::Default,
        execution_profile: Some(ExecutionProfile::parse("team-a").unwrap()),
        cost_rank: 1,
        state: PresetState::Active,
        onboarded_grade: None,
        calibrated_grade: None,
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 0,
        cooling_until_ms: None,
        async_only: false,
    };
    assert_eq!(
        recovery::preset_quota_pool(&preset, None),
        "pool:agy:team-a"
    );
    assert_eq!(
        recovery::preset_quota_pool(&preset, Some("custom-pool")),
        "custom-pool"
    );

    let hints = FaultHints::default();
    let mk = |wrapper: Option<&str>, exit: Option<i64>| {
        let mut m = sample_meta(JOB, None);
        m.agent_return = None;
        m.wrapper_error = wrapper.map(str::to_string);
        m.exit_code = exit;
        m
    };
    assert!(matches!(
        classify_remote_fault(&mk(Some(RATE_LIMITED), None), &hints, 1000),
        Some(RemoteFaultKind::RateLimited { .. })
    ));
    assert!(matches!(
        classify_remote_fault(&mk(Some(QUOTA_EXHAUSTED), None), &hints, 1000),
        Some(RemoteFaultKind::QuotaExhausted { .. })
    ));
    assert!(matches!(
        classify_remote_fault(&mk(Some(AUTH_FAILURE), None), &hints, 1000),
        Some(RemoteFaultKind::AuthFailure { .. })
    ));
    assert!(matches!(
        classify_remote_fault(&mk(Some(AUTH_REVOKED), None), &hints, 1000),
        Some(RemoteFaultKind::AuthFailure { .. })
    ));
    assert!(matches!(
        classify_remote_fault(&mk(None, Some(1)), &hints, 1000),
        Some(RemoteFaultKind::ExitNoCommits {
            exit_code: Some(1),
            ..
        })
    ));
}

#[test]
fn post_run_handback_and_zero_work_exits_never_strike_nodes() {
    let hints = FaultHints::default();
    let mk = |wrapper: Option<&str>, exit: Option<i64>| {
        let mut m = sample_meta(JOB, None);
        m.agent_return = None;
        m.wrapper_error = wrapper.map(str::to_string);
        m.exit_code = exit;
        m
    };

    // Post-run exit 125 + sandbox_failed (>= 60s) is a hand-back failure:
    // classified for bounded recovery and never strikes the compute node.
    let mut long_125 = mk(Some("sandbox_failed"), Some(125));
    long_125.seconds = 1450;
    assert!(long_125.is_post_run_handback_failure());
    let f125 = super::ending(&long_125).expect_err("handback fault");
    assert_eq!(f125.evidence, "agent_handback_failed");
    assert!(!f125.strike);
    assert_eq!(f125.next, spawn_postgres::FaultNext::Queued);
    assert!(matches!(
        classify_remote_fault(&long_125, &hints, 1000),
        Some(RemoteFaultKind::ExitNoCommits {
            exit_code: Some(125),
        })
    ));

    // Early startup exit 125 + sandbox_failed (< 60s) still strikes the node.
    let mut early_125 = mk(Some("sandbox_failed"), Some(125));
    early_125.seconds = 5;
    assert!(!early_125.is_post_run_handback_failure());
    let f_early = super::ending(&early_125).expect_err("startup sandbox fault");
    assert_eq!(f_early.evidence, "wrapper_error");
    assert!(f_early.strike);
    assert!(classify_remote_fault(&early_125, &hints, 1000).is_none());

    // Engine exited 0 yet post-run settlement emitted sandbox_failed: unstruck + recoverable.
    let zero_sandbox = mk(Some("sandbox_failed"), Some(0));
    assert!(zero_sandbox.is_post_run_handback_failure());
    let f0 = super::ending(&zero_sandbox).expect_err("zero sandbox fault");
    assert_eq!(f0.evidence, "agent_handback_failed");
    assert!(!f0.strike);
    assert!(matches!(
        classify_remote_fault(&zero_sandbox, &hints, 1000),
        Some(RemoteFaultKind::ExitNoCommits { exit_code: Some(0) })
    ));

    // Non-zero zero-work CLI exits (1, 3) requeue without striking the compute node.
    for code in [1, 3] {
        let mut zero_work = sample_meta(JOB, None);
        zero_work.exit_code = Some(code);
        if let Some(ref mut ret) = zero_work.agent_return {
            ret.head = ret.base.clone();
            ret.bundle_bytes = 0;
        }
        let f = super::ending(&zero_work).expect_err("zero work exit");
        assert_eq!(f.evidence, "agent_failed_no_work");
        assert!(!f.strike, "CLI exit {code} must not strike compute node");
        assert_eq!(f.next, spawn_postgres::FaultNext::Queued);
    }

    assert!(super::HANDOFF_FOOTER.contains("afresh for each delivery"));
}

fn cooled(pool: &str, until_ms: i64) -> QuotaPoolEvent {
    QuotaPoolEvent::Cooled {
        pool_id: pool.to_string(),
        cooling_until_ms: until_ms,
        reason: "rate_limited".to_string(),
    }
}

#[test]
fn pool_aimd_halves_to_floor_one_on_repeated_429s() {
    let mut tracker = PoolTracker::with_cap(8);
    for expected in [4, 2, 1, 1] {
        tracker.apply(&cooled("pool-a", 1_000));
        assert_eq!(tracker.get("pool-a").expect("pool").admitted, expected);
    }
    assert_eq!(tracker.get("pool-a").expect("pool").cap, 8);
}

#[test]
fn pool_recovery_admission_waits_for_cooldown_concurrency_and_spacing() {
    let mut tracker = PoolTracker::with_cap(4);
    tracker.apply(&cooled("pool-a", 10_000));
    match tracker.admission("pool-a", 9_999, 0) {
        PoolAdmission::Wait {
            reason: PoolWaitReason::Cooling {},
            until_ms: Some(10_000),
        } => {}
        other => panic!("expected cooling wait, got {other:?}"),
    }
    assert!(matches!(
        tracker.admission("pool-a", 10_000, 2),
        PoolAdmission::Wait {
            reason: PoolWaitReason::Concurrency {},
            until_ms: None
        }
    ));
    assert!(matches!(
        tracker.admission("pool-a", 10_000, 0),
        PoolAdmission::Admit {
            admitted: 2,
            cap: 4
        }
    ));
    tracker.apply(&QuotaPoolEvent::Admitted {
        pool_id: "pool-a".into(),
        job_id: "agent-00000001".into(),
        at_ms: 10_000,
    });
    assert!(matches!(
        tracker.admission("pool-a", 10_001, 0),
        PoolAdmission::Wait {
            reason: PoolWaitReason::Spacing {},
            until_ms: Some(20_000)
        }
    ));
    assert!(matches!(
        tracker.admission("pool-a", 20_000, 0),
        PoolAdmission::Admit { .. }
    ));
}

#[test]
fn pool_success_ramps_one_per_result_up_to_configured_cap() {
    let mut tracker = PoolTracker::with_cap(3);
    tracker.apply(&cooled("pool-a", 1));
    assert_eq!(tracker.get("pool-a").expect("pool").admitted, 1);
    for expected in [2, 3, 3] {
        tracker.apply(&QuotaPoolEvent::Succeeded {
            pool_id: "pool-a".into(),
        });
        assert_eq!(tracker.get("pool-a").expect("pool").admitted, expected);
    }
    assert_eq!(recovery::pool_admission_cap_from(&|_| Some("9".into())), 9);
    assert_eq!(
        recovery::pool_admission_cap_from(&|_| Some("0".into())),
        spawn_core::task_recovery::DEFAULT_POOL_ADMISSION_CAP
    );
    assert_eq!(
        recovery::pool_admission_cap_from(&|_| Some("999".into())),
        spawn_core::task_recovery::MAX_POOL_ADMISSION_CAP
    );
}

#[test]
fn log_quota_and_rate_limit_detection_and_untruncated_revise_brief() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-traj-log-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("log"), "⚠ Individual quota reached.\n").expect("quota log");
    let q = super::detect_quota_or_rate_limit_in_log(&dir).expect("quota detected");
    assert_eq!(q.evidence, spawn_core::node_proto::result::QUOTA_EXHAUSTED);
    assert_eq!(q.next, spawn_postgres::FaultNext::DeadLetter);
    assert!(!q.strike);

    std::fs::write(
        dir.join("log"),
        "upstream returned HTTP 429 too many requests\n",
    )
    .expect("429 log");
    let rl = super::detect_quota_or_rate_limit_in_log(&dir).expect("429 detected");
    assert_eq!(rl.evidence, spawn_core::node_proto::result::RATE_LIMITED);
    assert_eq!(rl.next, spawn_postgres::FaultNext::DeadLetter);

    std::fs::write(dir.join("log"), "all tests passed\n").expect("clean log");
    assert!(super::detect_quota_or_rate_limit_in_log(&dir).is_none());
    let _ = std::fs::remove_dir_all(&dir);

    let long_note = format!(
        "gate failed:\n{}",
        "x".repeat(super::MAX_PROMPT_BYTES + 1024)
    );
    let facts = super::TaskFacts {
        id: 42,
        mission_id: 1,
        state: "revise".into(),
        revisions: 1,
        review_note: Some(long_note.clone()),
        draft_only: false,
        brief: "Fix the bug.".into(),
        agent_id: "agent_worker_w_42".into(),
        session_id: "session_worker_w_42".into(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };
    let (inline_prompt, ext_brief) = super::build_remote_prompt(
        42,
        &facts,
        &crate::remote_main_sync::MainSync::UpToDate,
        super::Footer::Handoff,
        None,
        None,
        None,
    );
    let ext = ext_brief.expect("long revise note must use external brief.md");
    assert!(inline_prompt.contains(".spawn/context/brief.md"));
    assert!(ext.contains(&long_note));
}

#[test]
fn multi_account_local_quota_peer_and_family_cool_scope_contract() {
    use spawn_postgres::{NodeBeatCheck, NodeLocalQuota, NodeOutage, NodeStatus, NodeV1};

    let mk_preset = |id: &str, engine: &str, model: &str| GradedPreset {
        preset_id: id.into(),
        engine_label: engine.into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 1,
        state: PresetState::Active,
        onboarded_grade: None,
        calibrated_grade: None,
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 0,
        cooling_until_ms: None,
        async_only: false,
    };

    let agy_opus = mk_preset("agy-claude-opus-5-5", "agy", "claude-opus-5-5");
    let agy_sonnet = mk_preset("agy-claude-sonnet-5-5", "agy", "claude-sonnet-5-5");
    let agy_neon = mk_preset("agy-neon-high", "agy", "gemini-4-neon-high");
    let ark_ds = mk_preset("volc-ds-1214", "claude", "deepseek-v4.1-flash-1214");

    // Same pool + same family -> cools; same pool + different family -> must NOT cool.
    assert!(recovery::preset_matches_cool_scope(
        Some(&agy_opus),
        &agy_sonnet,
        "pool:agy:default",
        "pool:agy:default"
    ));
    assert!(!recovery::preset_matches_cool_scope(
        Some(&agy_opus),
        &agy_neon,
        "pool:agy:default",
        "pool:agy:default"
    ));
    assert!(!recovery::preset_matches_cool_scope(
        Some(&agy_opus),
        &agy_sonnet,
        "pool:agy:default",
        "pool:agy:neon-top"
    ));

    let mk_quota = |profile: &str, family: &str, rem: Option<u8>, disabled: bool| NodeLocalQuota {
        engine: "agy".into(),
        profile: profile.into(),
        family: family.into(),
        remaining_pct: rem,
        five_hour_pct: rem,
        weekly_pct: rem,
        disabled,
        reset_at_ms: None,
        five_hour_reset_at_ms: None,
        weekly_reset_at_ms: None,
        probed_at_ms: 1_000,
        account_fp: None,
        account_label: None,
    };
    let mk_node = |quotas: Vec<NodeLocalQuota>| NodeV1 {
        name: "n252".into(),
        node_id: Some("id1".into()),
        cell_id: "default".into(),
        status: NodeStatus::Active,
        drained: false,
        degraded: false,
        outage: NodeOutage::Clear,
        host_fault_strikes: 0,
        boot_id: None,
        beat_seq: 1,
        last_beat_ms: Some(1_000),
        spec_sha256: None,
        spec: None,
        warm_bases: Vec::new(),
        power: None,
        build_sha: None,
        node_version: None,
        load1_milli: None,
        cpu_pct_tenths: None,
        mem_available_mb: None,
        mem_total_bytes: None,
        mem_avail_bytes: None,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        capacities: None,
        beat_check: NodeBeatCheck::default(),
        beat_state: None,
        unready_reasons: Vec::new(),
        scratch_free_mb: None,
        scratch_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        upgrade: None,
        guardian: None,
        gate_toolchain: None,
        local_quotas: quotas,
    };

    // 3-account n252: kw depleted (0%/disabled), an (55%) & q1 (93%) healthy -> healthy peer exists.
    let multi = vec![mk_node(vec![
        mk_quota("default", "claude_gpt", Some(0), true),
        mk_quota("t3-an", "claude_gpt", Some(55), false),
        mk_quota("t3-q1", "claude_gpt", Some(93), false),
    ])];
    assert!(recovery::has_healthy_local_quota_peer(
        &multi, &agy_opus, None
    ));
    assert!(recovery::has_healthy_local_quota_peer(
        &multi,
        &agy_opus,
        Some("default")
    ));
    // Non-local-quota preset (Ark Claude API) always returns false -> cools normally.
    assert!(!recovery::has_healthy_local_quota_peer(
        &multi, &ark_ds, None
    ));

    // Single-account node with stale 5% reading -> must NOT be mistaken for a healthy peer.
    let single_stale = vec![mk_node(vec![mk_quota(
        "default",
        "claude_gpt",
        Some(5),
        false,
    )])];
    assert!(!recovery::has_healthy_local_quota_peer(
        &single_stale,
        &agy_opus,
        None
    ));

    // All 3 accounts exhausted -> returns false -> cools pool normally.
    let all_zero = vec![mk_node(vec![
        mk_quota("default", "claude_gpt", Some(0), true),
        mk_quota("t3-an", "claude_gpt", Some(0), true),
        mk_quota("t3-q1", "claude_gpt", Some(0), false),
    ])];
    assert!(!recovery::has_healthy_local_quota_peer(
        &all_zero, &agy_opus, None
    ));
}
