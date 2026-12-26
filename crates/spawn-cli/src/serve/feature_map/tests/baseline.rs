#![cfg(test)]

use serde_json::json;
use spawn_core::coord::{
    BaselineAttestationStatement, BaselineCheckResult, Sha256, Text, TrustPolicy,
    baseline_check_digest,
};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;
use spawn_postgres::testing::TestSchema;

use super::super::chain_proof::{
    LivePromotionPolicy, VerifyClock, VerifyEnv, attach_single_truth, verify_mission_tasks_crypto,
};
use super::chain_proof_e2e::test_spec;

const SIGNER: &str = "orb-gate";

#[test]
fn signed_baseline_attestation_lifts_trusted_and_rejects_tampered() {
    let schema = TestSchema::new("fm_baseline");
    let store = schema.store();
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
            input_digest: None,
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
        trust_digest: None,
        config_error: None,
        clock: VerifyClock::from_env(crate::serve::now_ms()),
        prefetched_probes: None,
        prefetched_source_reds: None,
    };
    let ctx = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let specs = vec![
        test_spec("leaf-a", "capability", None, None, &[], true),
        test_spec("leaf-b", "capability", None, None, &[], true),
    ];
    let mut rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let summary = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx,
        &mut rows,
    );
    assert_eq!((summary.live, summary.unproven), (1, 1));
    assert_eq!(
        rows[1]["single_truth"]["cause"], "missing_signature",
        "uncovered feature on a valid signed baseline must report missing_signature: {rows:?}"
    );

    store
        .feature_attestation_upsert(mission_id, head, "{}", "bad-sig")
        .unwrap();
    let ctx_bad = verify_mission_tasks_crypto(&store, &mission_v, None, Some(&anchor), &env);
    let mut bad_rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let bad_sum = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx_bad,
        &mut bad_rows,
    );
    assert_eq!(bad_sum.verified, 0);
    assert_eq!(bad_rows[0]["single_truth"]["cause"], "untrusted_signature");
    assert!(
        bad_rows[0]["single_truth"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("canonical statement")),
        "tampered baseline rejection reason must surface: {bad_rows:?}"
    );
}

fn check_result(id: &str, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.into(),
        check_digest: baseline_check_digest("check", "tests"),
        exit: i32::from(!passed),
        passed,
        tests: 3,
        output_digest: Sha256::of(id.as_bytes()),
        input_digest: None,
    }
}

fn store_signed(
    store: &spawn_postgres::PostgresStore,
    mission_id: i64,
    key: &SigningKey,
    stmt: &BaselineAttestationStatement,
) {
    let bytes = stmt.encode().unwrap();
    let sig = key.sign_b64u(&bytes);
    store
        .feature_attestation_upsert_for_signer(
            mission_id,
            stmt.commit.as_str(),
            stmt.signer.as_str(),
            &String::from_utf8(bytes).unwrap(),
            &sig,
        )
        .unwrap();
}

fn eval_two_leaves(
    store: &spawn_postgres::PostgresStore,
    mission_id: i64,
    head: &str,
    now: i64,
    trust: &TrustPolicy,
) -> (
    super::super::chain_proof::SingleTruthContext,
    Vec<serde_json::Value>,
    super::super::chain_proof::SingleTruthSummary,
) {
    let mission_v = json!({"id": mission_id, "baseline": null, "tasks": []});
    let anchor = json!({"event": 9, "ok": true, "head": head, "at_ms": now});
    let env = VerifyEnv {
        cas_dir: None,
        trust: Some(trust),
        trust_digest: None,
        config_error: None,
        clock: VerifyClock::from_env(now),
        prefetched_probes: None,
        prefetched_source_reds: None,
    };
    let specs = vec![
        test_spec("leaf-a", "capability", None, None, &[], true),
        test_spec("leaf-b", "capability", None, None, &[], true),
    ];
    let ctx = verify_mission_tasks_crypto(store, &mission_v, None, Some(&anchor), &env);
    let mut rows = vec![
        json!({"id": "leaf-a", "status": "planned", "sources": []}),
        json!({"id": "leaf-b", "status": "planned", "sources": []}),
    ];
    let summary = attach_single_truth(
        &specs,
        LivePromotionPolicy::SpawnDeployAnchor {
            anchor: Some(&anchor),
        },
        &ctx,
        &mut rows,
    );
    (ctx, rows, summary)
}

#[test]
fn multi_signer_baseline_merges_disjoint_results_and_fails_closed_on_conflict() {
    let schema = TestSchema::new("fm_baseline_multi");
    let store = schema.store();
    let mission_id = store
        .mission_add("Multi Signer", &json!(["/tmp/spawn-multi-repo"]), "human")
        .unwrap();
    let (key_a, key_b) = (
        SigningKey::from_seed(&[11; 32]).unwrap(),
        SigningKey::from_seed(&[22; 32]).unwrap(),
    );
    let (signer_a, signer_b) = ("n252-gate", "orb-gate");
    let (ver_a, ver_b) = (Sha256::of(b"verifier-n252"), Sha256::of(b"verifier-orb"));
    let reg = Sha256::of(b"shared-registry");

    let mut trust = TrustPolicy::default();
    for (s, k, v) in [(signer_a, &key_a, ver_a), (signer_b, &key_b, ver_b)] {
        trust.insert_gate_key(s, k.public_key().0);
        trust.insert_gate_verifier_digest(s, v);
    }

    let head = "2222222222222222222222222222222222222222";
    let now = crate::serve::now_ms();
    let put = |key: &SigningKey, signer: &str, r, v, ts, results| {
        let st = BaselineAttestationStatement {
            commit: CommitId::new(head).unwrap(),
            registry_digest: r,
            verifier_digest: v,
            signer: Text::new(signer).unwrap(),
            issued_at_ms: Some(ts),
            results,
        };
        store_signed(&store, mission_id, key, &st);
    };

    // 1. Disjoint results from both trusted signers merge cleanly; both features become live.
    put(
        &key_a,
        signer_a,
        reg,
        ver_a,
        now - 10_000,
        vec![check_result("leaf-a", true)],
    );
    put(
        &key_b,
        signer_b,
        reg,
        ver_b,
        now - 5_000,
        vec![check_result("leaf-b", true)],
    );
    let (ctx, rows, summary) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert_eq!(
        ctx.baseline.as_ref().unwrap().statement.issued_at_ms,
        Some(now - 10_000)
    );
    assert_eq!((summary.live, summary.unproven), (2, 0), "{rows:?}");

    // 2. Same feature ID: signer_a passes leaf-a, signer_b fails leaf-a -> fail closed (unproven).
    put(
        &key_b,
        signer_b,
        reg,
        ver_b,
        now - 2_000,
        vec![check_result("leaf-a", false), check_result("leaf-b", true)],
    );
    let (_, conflict_rows, conflict_sum) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert_eq!((conflict_sum.live, conflict_sum.unproven), (1, 1));
    assert_eq!(conflict_rows[0]["single_truth"]["kind"], "unproven");
    assert_eq!(conflict_rows[1]["single_truth"]["kind"], "live");

    // 3. Disagreement on registry_digest fails closed (rejects the entire merged baseline).
    put(
        &key_b,
        signer_b,
        Sha256::of(b"other-registry"),
        ver_b,
        now - 1_000,
        vec![check_result("leaf-b", true)],
    );
    let (ctx_reg, _, _) = eval_two_leaves(&store, mission_id, head, now, &trust);
    assert!(ctx_reg.baseline.is_none());
    assert!(
        ctx_reg
            .baseline_rejected
            .as_deref()
            .is_some_and(|r| r.contains("registry_digest"))
    );
}
