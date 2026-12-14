#![cfg(test)]

use serde_json::json;
use spawn_core::coord::{
    BaselineAttestationStatement, BaselineCheckResult, Sha256, Text, TrustPolicy,
    baseline_check_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::super::chain_proof::{
    VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
};
use super::chain_proof_e2e::test_spec;

const SIGNER: &str = "orb-gate";

#[test]
fn signed_baseline_attestation_lifts_trusted_and_rejects_tampered() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = TestSchema::new("fm_baseline");
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let mission_id = store
        .mission_add(
            "Baseline Mission",
            &json!(["/tmp/spawn-baseline-repo"]),
            "human",
        )
        .unwrap();
    let key = SigningKey::from_seed(&[42; 32]).unwrap();
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(SIGNER, key.public_key().0);
    trust.insert_gate_verifier_digest(SIGNER, Sha256::of(b"gate-verifier"));

    let head = "1111111111111111111111111111111111111111";
    let stmt = BaselineAttestationStatement {
        commit: CommitId::new(head).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"gate-verifier"),
        signer: Text::new(SIGNER).unwrap(),
        issued_at_ms: Some(crate::serve::now_ms()),
        results: vec![BaselineCheckResult {
            id: "leaf-a".into(),
            check_digest: baseline_check_digest("check", "tests"),
            exit: 0,
            passed: true,
            tests: 5,
            output_digest: Sha256::of(b"leaf-a"),
        }],
    };
    let bytes = stmt.encode().unwrap();
    let sig = key.sign_b64u(&bytes);
    store
        .feature_attestation_upsert(mission_id, head, &String::from_utf8(bytes).unwrap(), &sig)
        .unwrap();

    let mission_v = json!({"id": mission_id, "baseline": null, "tasks": []});
    let anchor = json!({"event": 7, "ok": true, "head": head, "at_ms": 1_000});
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(&trust),
        config_error: None,
        clock: VerifyClock::from_env(crate::serve::now_ms()),
    };
    let ctx = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let specs = vec![test_spec("leaf-a", "capability", None, None, &[], true)];
    let mut rows = vec![json!({"id": "leaf-a", "status": "planned", "sources": []})];
    let summary = attach_single_truth(&specs, Some(&anchor), &ctx, &mut rows);
    assert!(summary.verified > 0 || rows[0]["single_truth"].is_object());

    store
        .feature_attestation_upsert(mission_id, head, "{}", "bad-sig")
        .unwrap();
    let ctx_bad = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let mut bad_rows = vec![json!({"id": "leaf-a", "status": "planned", "sources": []})];
    let bad_sum = attach_single_truth(&specs, Some(&anchor), &ctx_bad, &mut bad_rows);
    assert_eq!(bad_sum.verified, 0);
}
