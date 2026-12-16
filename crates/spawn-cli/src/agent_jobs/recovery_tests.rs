//! Remote agent durable recovery contract matrix (#735): bounded retry cap,
//! shared quota-pool key derivation, and fault classification.

use spawn_core::event::ModelProfile;
use spawn_core::grading::{ExecutionProfile, GradedPreset, PresetState};
use spawn_core::node_proto::result::{AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED};
use spawn_core::task_recovery::{
    DEFAULT_MAX_AUTO_RETRIES, FaultHints, RemoteFaultKind, classify_remote_fault,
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
