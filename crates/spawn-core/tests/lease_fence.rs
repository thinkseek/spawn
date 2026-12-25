//! Cross-repo Cairn proof integrity & safety tests for `spec/cairn/lease_fence.ca`.

use std::path::PathBuf;

use serde_json::Value;
use spawn_core::node_proto::codec::sha256_hex;
use spawn_core::node_proto::lease_fence_verified::{
    SpawnLeaseFenceFailoverPolicyStatus, SpawnLeaseFenceKillReason,
    spawn_lease_fence_effective_self_fence_grace_ns,
    spawn_lease_fence_effective_self_fence_margin_ns, spawn_lease_fence_kill_grace_ns,
    spawn_lease_fence_validate_failover_policy,
};

const SEC_NS: i64 = 1_000_000_000;

#[test]
fn cairn_lease_fence_proof_sha256_matches_source_and_rust_artifact() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let proof_raw =
        std::fs::read_to_string(root.join("spec/cairn/lease_fence.proof.json")).expect("proof");
    let proof: Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["go_package"], "leases");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 5_000);

    let ca_bytes = std::fs::read(root.join("spec/cairn/lease_fence.ca")).expect("read .ca");
    let want_ca = proof["sources"][0]["sha256"]
        .as_str()
        .expect("source sha256");
    assert_eq!(
        sha256_hex(&ca_bytes),
        want_ca,
        "spec/cairn/lease_fence.ca drifted from lease_fence.proof.json"
    );

    let rs_bytes =
        std::fs::read(root.join("crates/spawn-core/src/node_proto/lease_fence_verified.rs"))
            .expect("read generated rust");
    let want_rs = proof["rust_sha256"].as_str().expect("rust_sha256");
    assert_eq!(
        sha256_hex(&rs_bytes),
        want_rs,
        "lease_fence_verified.rs drifted from lease_fence.proof.json"
    );
}

#[test]
fn cairn_lease_fence_margin_grace_and_policy_invariants_hold() {
    assert_eq!(spawn_lease_fence_effective_self_fence_margin_ns(0), 0);
    assert_eq!(spawn_lease_fence_effective_self_fence_margin_ns(-5), 0);
    assert_eq!(
        spawn_lease_fence_effective_self_fence_margin_ns(15 * SEC_NS),
        5 * SEC_NS
    );
    assert_eq!(
        spawn_lease_fence_effective_self_fence_grace_ns(15 * SEC_NS),
        2_500_000_000
    );
    assert_eq!(
        spawn_lease_fence_effective_self_fence_margin_ns(30 * SEC_NS),
        10 * SEC_NS
    );
    assert_eq!(
        spawn_lease_fence_effective_self_fence_grace_ns(30 * SEC_NS),
        5 * SEC_NS
    );
    assert_eq!(
        spawn_lease_fence_effective_self_fence_margin_ns(90 * SEC_NS),
        10 * SEC_NS
    );

    // Exhaustive check over all 5 KillReason discriminants (0..=4)
    for code in 0..=4_i32 {
        let reason = SpawnLeaseFenceKillReason::from_i32(code).expect("valid kill reason");
        let g = spawn_lease_fence_kill_grace_ns(reason, 10 * SEC_NS, 15 * SEC_NS);
        match reason {
            SpawnLeaseFenceKillReason::SelfFenced => assert_eq!(g, 2_500_000_000),
            SpawnLeaseFenceKillReason::DrainTimeout => assert_eq!(g, 5 * SEC_NS),
            SpawnLeaseFenceKillReason::Fenced
            | SpawnLeaseFenceKillReason::Revoked
            | SpawnLeaseFenceKillReason::Unknown => assert_eq!(g, 10 * SEC_NS),
        }
    }
    assert!(SpawnLeaseFenceKillReason::from_i32(5).is_none());

    // Failover policy bounds & cross-repo safety invariant
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(10_000, 15_000, 5_000),
        SpawnLeaseFenceFailoverPolicyStatus::Valid
    );
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(9_999, 15_000, 5_000),
        SpawnLeaseFenceFailoverPolicyStatus::InvalidLostMs
    );
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(30_000, 14_999, 5_000),
        SpawnLeaseFenceFailoverPolicyStatus::InvalidLeaseTtlMs
    );
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(30_000, 30_000, 4_999),
        SpawnLeaseFenceFailoverPolicyStatus::InvalidGraceMs
    );
    assert_eq!(
        spawn_lease_fence_validate_failover_policy(30_000, 300_001, 5_000),
        SpawnLeaseFenceFailoverPolicyStatus::InvalidLeaseTtlMs
    );
}
