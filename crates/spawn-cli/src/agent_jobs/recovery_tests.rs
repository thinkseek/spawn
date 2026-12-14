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
