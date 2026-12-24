//! Cross-repo Cairn proof integrity & exhaustiveness tests for `spec/cairn/result_outcome.ca`.

use std::path::PathBuf;

use serde_json::Value;
use spawn_core::node_proto::codec::sha256_hex;
use spawn_core::node_proto::result::{
    POST_RUN_HANDBACK_MIN_SECONDS, WRAP_FAILED_EXIT, WrapperDisposition, WrapperErrorKind,
};
use spawn_core::node_proto::result_outcome_verified::{
    SpawnResultOutcomeOutcomeKind, SpawnResultOutcomeProcessStatus,
    SpawnResultOutcomeResultWireInput, SpawnResultOutcomeWrapperField,
    SpawnResultOutcomeWrapperKind, spawn_result_outcome_classify_wire_outcome,
    spawn_result_outcome_classify_wrapper_disposition,
    spawn_result_outcome_is_post_run_handback_failure,
};

#[test]
fn cairn_result_outcome_proof_sha256_matches_source_and_rust_artifact() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let proof_raw =
        std::fs::read_to_string(root.join("spec/cairn/result_outcome.proof.json")).expect("proof");
    let proof: Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["go_package"], "result");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 10_000);

    let ca_bytes = std::fs::read(root.join("spec/cairn/result_outcome.ca")).expect("read .ca");
    let want_ca = proof["sources"][0]["sha256"]
        .as_str()
        .expect("source sha256");
    assert_eq!(
        sha256_hex(&ca_bytes),
        want_ca,
        "spec/cairn/result_outcome.ca drifted from result_outcome.proof.json"
    );

    let rs_bytes =
        std::fs::read(root.join("crates/spawn-core/src/node_proto/result_outcome_verified.rs"))
            .expect("read generated rust");
    let want_rs = proof["rust_sha256"].as_str().expect("rust_sha256");
    assert_eq!(
        sha256_hex(&rs_bytes),
        want_rs,
        "result_outcome_verified.rs drifted from result_outcome.proof.json"
    );
}

#[test]
fn cairn_result_outcome_wire_precedence_holds() {
    let base = SpawnResultOutcomeResultWireInput {
        timed_out: false,
        self_fenced: false,
        wrapper_field: SpawnResultOutcomeWrapperField::Absent,
        process_status: SpawnResultOutcomeProcessStatus::Neither,
        exit_code: 0,
    };
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(base),
        SpawnResultOutcomeOutcomeKind::InvalidNoOutcome
    );
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            timed_out: true,
            self_fenced: true,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::InvalidTimedOutAndSelfFenced
    );
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            process_status: SpawnResultOutcomeProcessStatus::Both,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::InvalidExitAndSignal
    );
    for bad in [-1_i64, 256_i64, i64::MIN, i64::MAX] {
        assert_eq!(
            spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
                process_status: SpawnResultOutcomeProcessStatus::Exited,
                exit_code: bad,
                ..base
            }),
            SpawnResultOutcomeOutcomeKind::InvalidExitCode
        );
    }
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            wrapper_field: SpawnResultOutcomeWrapperField::Empty,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::InvalidWrapperError
    );
    // Strict §6.2 precedence: SelfFenced > WrapperError > TimedOut > Signalled > Exited
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            self_fenced: true,
            wrapper_field: SpawnResultOutcomeWrapperField::Present,
            process_status: SpawnResultOutcomeProcessStatus::Exited,
            exit_code: 0,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::SelfFenced
    );
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            timed_out: true,
            wrapper_field: SpawnResultOutcomeWrapperField::Present,
            process_status: SpawnResultOutcomeProcessStatus::Exited,
            exit_code: 125,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::WrapperError
    );
    assert_eq!(
        spawn_result_outcome_classify_wire_outcome(SpawnResultOutcomeResultWireInput {
            timed_out: true,
            process_status: SpawnResultOutcomeProcessStatus::Signalled,
            ..base
        }),
        SpawnResultOutcomeOutcomeKind::TimedOut
    );
}

#[test]
fn cairn_result_outcome_handback_and_all_21_wrappers_hold() {
    // Handback threshold boundary (59s vs 60s)
    assert!(!spawn_result_outcome_is_post_run_handback_failure(
        SpawnResultOutcomeWrapperKind::SandboxFailed,
        true,
        WRAP_FAILED_EXIT,
        (POST_RUN_HANDBACK_MIN_SECONDS - 1).cast_signed(),
    ));
    assert!(spawn_result_outcome_is_post_run_handback_failure(
        SpawnResultOutcomeWrapperKind::SandboxFailed,
        true,
        WRAP_FAILED_EXIT,
        POST_RUN_HANDBACK_MIN_SECONDS.cast_signed(),
    ));
    assert_eq!(
        WrapperErrorKind::SandboxFailed {}.disposition(Some(0), 0),
        WrapperDisposition::HandbackRequeue
    );
    assert_eq!(
        WrapperErrorKind::SandboxFailed {}.disposition(Some(125), 59),
        WrapperDisposition::NodeFault
    );
    assert_eq!(
        WrapperErrorKind::SandboxFailed {}.disposition(Some(125), 60),
        WrapperDisposition::HandbackRequeue
    );

    // Exhaustive check over all 21 wrapper discriminants (0..=20)
    for code in 0..=20_i32 {
        let wk = SpawnResultOutcomeWrapperKind::from_i32(code).expect("valid wrapper kind");
        let disp = spawn_result_outcome_classify_wrapper_disposition(wk, false, 0, 0);
        match wk {
            SpawnResultOutcomeWrapperKind::TmpfsBudgetExceeded
            | SpawnResultOutcomeWrapperKind::AgentDrained => {
                assert_eq!(disp, WrapperDisposition::Requeue);
            }
            SpawnResultOutcomeWrapperKind::QuotaExhausted
            | SpawnResultOutcomeWrapperKind::RateLimited
            | SpawnResultOutcomeWrapperKind::AuthFailure
            | SpawnResultOutcomeWrapperKind::AuthRevoked => {
                assert_eq!(disp, WrapperDisposition::Dead);
            }
            _ => assert_eq!(disp, WrapperDisposition::NodeFault),
        }
    }
    assert!(SpawnResultOutcomeWrapperKind::from_i32(21).is_none());
}
